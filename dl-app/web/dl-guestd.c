/*
 * DaatLocus In-Browser Linux Guest Supervisor (`dl-guestd.c`).
 *
 * Cross-compiled to static `x86_64-unknown-linux-musl` by `dl-app/web/prepare.py`
 * and executed inside the 64-bit `qemu-system-x86_64.wasm` Linux VM on `/dev/ttyS0`.
 *
 * Formal contract guarantees (`backend/lean/DL/Terminal.lean`):
 * - Multiplexes up to 16 concurrent handles (`MAX_SLOTS = 16`).
 * - `tty = 0` (`PlatformAssumptions.nativePipes`): fd 0 = `/dev/null`
 *   (`Stdio.closed`), fd 1 & fd 2 = independent `pipe2` (`Stdio.pipe`),
 *   `setpgid(0, 0)`.
 * - `tty = 1` (`PlatformAssumptions.nativeTty` & `inputRelay`): real Linux
 *   kernel Unix98 PTY (`/dev/ptmx` -> `/dev/pts/N`), `setsid()`, `TIOCSCTTY`,
 *   non-blocking `POLLIN` + `POLLOUT` pump avoiding `n_tty` 4 KiB echo deadlock.
 * - `PlatformAssumptions.liveRelay`: output chunks emit `0x83 TAG_OUTPUT`
 *   immediately upon `poll()` readiness without waiting for input or exit.
 * - `PlatformAssumptions.drainTruthful` & `exitTruthful`: `0x84 TAG_EXIT` is
 *   never emitted until `waitpid` has reaped the child AND stdout/stderr pipes
 *   or PTY master have reached kernel EOF (with 150 ms post-exit process-group
 *   reclamation for lingering backgrounded descendants).
 */

#define _GNU_SOURCE

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/vfs.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#define MAGIC_0 0xD1u
#define MAGIC_1 0x4Cu
#define HEADER_LEN 11u
#define MAX_FRAME_PAYLOAD 65536u
#define MAX_SLOTS 16
#define MAX_STDIN_QUEUE 16384u
#define OUTPUT_CHUNK_BYTES 8192u
#define POST_EXIT_DRAIN_MS 150LL

/* Host -> Guest frame tags */
#define TAG_SPAWN       0x01u
#define TAG_WRITE_STDIN 0x02u
#define TAG_KILL        0x03u
#define TAG_SYNC_FS     0x04u
#define TAG_PING        0x05u

/* Guest -> Host frame tags */
#define TAG_READY       0x80u
#define TAG_SPAWN_ACK   0x81u
#define TAG_INPUT_ACK   0x82u
#define TAG_OUTPUT      0x83u
#define TAG_EXIT        0x84u
#define TAG_SYNC_ACK    0x85u

typedef struct {
    int active;
    int is_tty;
    uint32_t handle_id;
    pid_t pid;
    pid_t pgid;
    int in_fd;      /* PTY master fd (duplicated or shared with out_fd), -1 if pipe mode */
    int out_fd;     /* stdout pipe read end or PTY master fd, -1 after EOF */
    int err_fd;     /* stderr pipe read end, -1 in PTY mode or after EOF */
    int reaped;
    int wait_status;
    int kill_sent_after_reap;
    int64_t reaped_at_ms;

    /* Non-blocking stdin write state for PTY handles */
    int has_pending_input;
    uint32_t pending_input_seq;
    size_t in_len;
    size_t in_off;
    uint8_t in_buf[MAX_STDIN_QUEUE];
} slot_t;

static slot_t g_slots[MAX_SLOTS];
static int g_serial_fd = -1;
static int g_sig_pipe[2] = {-1, -1};

/* Outgoing serial ring/buffer so frames are never interleaved */
static uint8_t g_tx_buf[262144];
static size_t g_tx_len = 0;

/* Incoming serial frame parser buffer */
static uint8_t g_rx_buf[HEADER_LEN + MAX_FRAME_PAYLOAD];
static size_t g_rx_len = 0;

static int64_t monotonic_ms(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (int64_t)ts.tv_sec * 1000LL + (int64_t)(ts.tv_nsec / 1000000L);
}

static void write_u32_le(uint8_t *dst, uint32_t v) {
    dst[0] = (uint8_t)(v & 0xFFu);
    dst[1] = (uint8_t)((v >> 8) & 0xFFu);
    dst[2] = (uint8_t)((v >> 16) & 0xFFu);
    dst[3] = (uint8_t)((v >> 24) & 0xFFu);
}

static void write_i32_le(uint8_t *dst, int32_t v) {
    write_u32_le(dst, (uint32_t)v);
}

static uint16_t read_u16_le(const uint8_t *src) {
    return (uint16_t)((uint16_t)src[0] | ((uint16_t)src[1] << 8));
}

static uint32_t read_u32_le(const uint8_t *src) {
    return (uint32_t)src[0]
        | ((uint32_t)src[1] << 8)
        | ((uint32_t)src[2] << 16)
        | ((uint32_t)src[3] << 24);
}

static void sigchld_handler(int signo) {
    (void)signo;
    int saved = errno;
    uint8_t byte = 1;
    if (g_sig_pipe[1] >= 0) {
        ssize_t ignored = write(g_sig_pipe[1], &byte, 1);
        (void)ignored;
    }
    errno = saved;
}

static int set_nonblocking(int fd) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0) return -1;
    return fcntl(fd, F_SETFL, flags | O_NONBLOCK);
}

static void flush_tx(void) {
    size_t off = 0;
    while (off < g_tx_len) {
        ssize_t n = write(g_serial_fd, g_tx_buf + off, g_tx_len - off);
        if (n > 0) {
            off += (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            break;
        } else {
            break;
        }
    }
    if (off > 0) {
        if (off < g_tx_len) {
            memmove(g_tx_buf, g_tx_buf + off, g_tx_len - off);
        }
        g_tx_len -= off;
    }
}

static void enqueue_frame(uint8_t tag, uint32_t handle_id, const uint8_t *payload, uint32_t len) {
    if (len > MAX_FRAME_PAYLOAD) {
        len = MAX_FRAME_PAYLOAD;
    }
    size_t needed = HEADER_LEN + (size_t)len;
    if (g_tx_len + needed > sizeof(g_tx_buf)) {
        /* Drain blocking briefly if TX buffer is saturated */
        int flags = fcntl(g_serial_fd, F_GETFL, 0);
        if (flags >= 0) {
            (void)fcntl(g_serial_fd, F_SETFL, flags & ~O_NONBLOCK);
            while (g_tx_len > 0) {
                flush_tx();
            }
            (void)fcntl(g_serial_fd, F_SETFL, flags);
        }
        if (g_tx_len + needed > sizeof(g_tx_buf)) {
            return;
        }
    }
    uint8_t *hdr = g_tx_buf + g_tx_len;
    hdr[0] = MAGIC_0;
    hdr[1] = MAGIC_1;
    hdr[2] = tag;
    write_u32_le(hdr + 3, handle_id);
    write_u32_le(hdr + 7, len);
    if (len > 0 && payload != NULL) {
        memcpy(hdr + HEADER_LEN, payload, len);
    }
    g_tx_len += needed;
    flush_tx();
}

static void send_ready(uint32_t nonce) {
    uint8_t buf[12];
    write_u32_le(buf, nonce);
    write_u32_le(buf + 4, (uint32_t)geteuid());
    write_u32_le(buf + 8, (uint32_t)getegid());
    enqueue_frame(TAG_READY, 0, buf, sizeof(buf));
}

static void send_spawn_ack(uint32_t handle_id, uint8_t ok, int32_t code, const char *msg) {
    uint8_t buf[512];
    size_t msg_len = msg ? strlen(msg) : 0;
    if (msg_len > sizeof(buf) - 5) {
        msg_len = sizeof(buf) - 5;
    }
    buf[0] = ok;
    write_i32_le(buf + 1, code);
    if (msg_len > 0) {
        memcpy(buf + 5, msg, msg_len);
    }
    enqueue_frame(TAG_SPAWN_ACK, handle_id, buf, (uint32_t)(5 + msg_len));
}

static void send_input_ack(uint32_t handle_id, uint32_t seq, uint8_t ok, int32_t err_code, const char *msg) {
    uint8_t buf[256];
    size_t msg_len = msg ? strlen(msg) : 0;
    if (msg_len > sizeof(buf) - 9) {
        msg_len = sizeof(buf) - 9;
    }
    write_u32_le(buf, seq);
    buf[4] = ok;
    write_i32_le(buf + 5, err_code);
    if (msg_len > 0) {
        memcpy(buf + 9, msg, msg_len);
    }
    enqueue_frame(TAG_INPUT_ACK, handle_id, buf, (uint32_t)(9 + msg_len));
}

static void send_exit(uint32_t handle_id, int wait_status) {
    uint8_t buf[5];
    if (WIFSIGNALED(wait_status)) {
        buf[0] = 1u;
        write_i32_le(buf + 1, (int32_t)WTERMSIG(wait_status));
    } else if (WIFEXITED(wait_status)) {
        buf[0] = 0u;
        write_i32_le(buf + 1, (int32_t)WEXITSTATUS(wait_status));
    } else {
        buf[0] = 0u;
        write_i32_le(buf + 1, 1);
    }
    enqueue_frame(TAG_EXIT, handle_id, buf, sizeof(buf));
}

static void close_slot_in_fd(slot_t *s) {
    if (s->in_fd >= 0) {
        if (s->in_fd != s->out_fd) {
            close(s->in_fd);
        }
        s->in_fd = -1;
    }
}

static void close_slot_out_fd(slot_t *s) {
    if (s->out_fd >= 0) {
        int fd = s->out_fd;
        s->out_fd = -1;
        if (s->in_fd == fd) {
            s->in_fd = -1;
        }
        close(fd);
    }
}

static void close_slot_err_fd(slot_t *s) {
    if (s->err_fd >= 0) {
        close(s->err_fd);
        s->err_fd = -1;
    }
}

static void maybe_finalize_slot(slot_t *s) {
    if (!s->active) return;
    if (!s->reaped || s->out_fd >= 0 || s->err_fd >= 0) {
        return;
    }
    if (s->has_pending_input) {
        send_input_ack(s->handle_id, s->pending_input_seq, 0, EPIPE, "Process exited before input completed");
        s->has_pending_input = 0;
    }
    close_slot_in_fd(s);
    send_exit(s->handle_id, s->wait_status);
    memset(s, 0, sizeof(*s));
    s->in_fd = -1;
    s->out_fd = -1;
    s->err_fd = -1;
}

static slot_t *find_slot_by_handle(uint32_t handle_id) {
    for (int i = 0; i < MAX_SLOTS; i++) {
        if (g_slots[i].active && g_slots[i].handle_id == handle_id) {
            return &g_slots[i];
        }
    }
    return NULL;
}

static slot_t *alloc_slot(void) {
    for (int i = 0; i < MAX_SLOTS; i++) {
        if (!g_slots[i].active) {
            memset(&g_slots[i], 0, sizeof(g_slots[i]));
            g_slots[i].in_fd = -1;
            g_slots[i].out_fd = -1;
            g_slots[i].err_fd = -1;
            return &g_slots[i];
        }
    }
    return NULL;
}

/* Open a real Linux Unix98 PTY pair without depending on libutil linkage */
static int open_unix98_pty(int *master_out, int *slave_out, uint16_t cols, uint16_t rows) {
    int master = posix_openpt(O_RDWR | O_NOCTTY | O_CLOEXEC);
    if (master < 0) {
        return -1;
    }
    if (grantpt(master) != 0 || unlockpt(master) != 0) {
        int saved = errno;
        close(master);
        errno = saved;
        return -1;
    }
    char slave_name[128];
    if (ptsname_r(master, slave_name, sizeof(slave_name)) != 0) {
        int saved = errno;
        close(master);
        errno = saved;
        return -1;
    }
    int slave = open(slave_name, O_RDWR | O_NOCTTY | O_CLOEXEC);
    if (slave < 0) {
        int saved = errno;
        close(master);
        errno = saved;
        return -1;
    }
    struct winsize ws;
    memset(&ws, 0, sizeof(ws));
    ws.ws_col = cols > 0 ? cols : 80;
    ws.ws_row = rows > 0 ? rows : 24;
    (void)ioctl(master, TIOCSWINSZ, &ws);
    *master_out = master;
    *slave_out = slave;
    return 0;
}

static void handle_spawn(uint32_t handle_id, const uint8_t *payload, uint32_t len) {
    if (handle_id == 0) {
        send_spawn_ack(handle_id, 0, EINVAL, "Handle ID 0 is reserved");
        return;
    }
    if (find_slot_by_handle(handle_id) != NULL) {
        send_spawn_ack(handle_id, 0, EEXIST, "Duplicate handle ID");
        return;
    }
    slot_t *slot = alloc_slot();
    if (!slot) {
        send_spawn_ack(handle_id, 0, EAGAIN, "Guest process capacity (16) exhausted");
        return;
    }
    if (len < 9) {
        send_spawn_ack(handle_id, 0, EINVAL, "Truncated SPAWN frame");
        return;
    }

    size_t pos = 0;
    uint8_t is_tty = payload[pos++];
    uint16_t cols = read_u16_le(payload + pos);
    pos += 2;
    uint16_t rows = read_u16_le(payload + pos);
    pos += 2;
    uint16_t cwd_len = read_u16_le(payload + pos);
    pos += 2;
    if (pos + cwd_len + 2 > len) {
        send_spawn_ack(handle_id, 0, EINVAL, "Invalid SPAWN cwd length");
        return;
    }
    char *cwd = (char *)malloc((size_t)cwd_len + 1);
    if (!cwd) {
        send_spawn_ack(handle_id, 0, ENOMEM, "Out of memory");
        return;
    }
    memcpy(cwd, payload + pos, cwd_len);
    cwd[cwd_len] = '\0';
    pos += cwd_len;

    uint16_t argc = read_u16_le(payload + pos);
    pos += 2;
    if (argc == 0 || argc > 512) {
        free(cwd);
        send_spawn_ack(handle_id, 0, EINVAL, "Invalid SPAWN argc");
        return;
    }
    char **argv = (char **)calloc((size_t)argc + 1, sizeof(char *));
    if (!argv) {
        free(cwd);
        send_spawn_ack(handle_id, 0, ENOMEM, "Out of memory");
        return;
    }
    for (uint16_t i = 0; i < argc; i++) {
        if (pos + 4 > len) goto bad_frame_argv;
        uint32_t alen = read_u32_le(payload + pos);
        pos += 4;
        if (alen > MAX_FRAME_PAYLOAD || pos + alen > len) goto bad_frame_argv;
        argv[i] = (char *)malloc((size_t)alen + 1);
        if (!argv[i]) goto bad_frame_argv;
        memcpy(argv[i], payload + pos, alen);
        argv[i][alen] = '\0';
        pos += alen;
    }

    if (pos + 2 > len) goto bad_frame_argv;
    uint16_t envc = read_u16_le(payload + pos);
    pos += 2;
    if (envc > 512) goto bad_frame_argv;
    char **envp = (char **)calloc((size_t)envc + 1, sizeof(char *));
    if (!envp) goto bad_frame_argv;
    for (uint16_t i = 0; i < envc; i++) {
        if (pos + 4 > len) goto bad_frame_envp;
        uint32_t elen = read_u32_le(payload + pos);
        pos += 4;
        if (elen > MAX_FRAME_PAYLOAD || pos + elen > len) goto bad_frame_envp;
        envp[i] = (char *)malloc((size_t)elen + 1);
        if (!envp[i]) goto bad_frame_envp;
        memcpy(envp[i], payload + pos, elen);
        envp[i][elen] = '\0';
        pos += elen;
    }

    int pty_master = -1, pty_slave = -1;
    int out_pipe[2] = {-1, -1};
    int err_pipe[2] = {-1, -1};
    int exec_err_pipe[2] = {-1, -1};

    if (pipe2(exec_err_pipe, O_CLOEXEC) != 0) {
        int err = errno;
        send_spawn_ack(handle_id, 0, err, strerror(err));
        goto cleanup_strings;
    }

    if (is_tty) {
        if (open_unix98_pty(&pty_master, &pty_slave, cols, rows) != 0) {
            int err = errno;
            close(exec_err_pipe[0]);
            close(exec_err_pipe[1]);
            send_spawn_ack(handle_id, 0, err, strerror(err));
            goto cleanup_strings;
        }
    } else {
        if (pipe2(out_pipe, O_CLOEXEC) != 0 || pipe2(err_pipe, O_CLOEXEC) != 0) {
            int err = errno;
            if (out_pipe[0] >= 0) { close(out_pipe[0]); close(out_pipe[1]); }
            if (err_pipe[0] >= 0) { close(err_pipe[0]); close(err_pipe[1]); }
            close(exec_err_pipe[0]);
            close(exec_err_pipe[1]);
            send_spawn_ack(handle_id, 0, err, strerror(err));
            goto cleanup_strings;
        }
    }

    pid_t pid = fork();
    if (pid < 0) {
        int err = errno;
        if (pty_master >= 0) close(pty_master);
        if (pty_slave >= 0) close(pty_slave);
        if (out_pipe[0] >= 0) { close(out_pipe[0]); close(out_pipe[1]); }
        if (err_pipe[0] >= 0) { close(err_pipe[0]); close(err_pipe[1]); }
        close(exec_err_pipe[0]);
        close(exec_err_pipe[1]);
        send_spawn_ack(handle_id, 0, err, strerror(err));
        goto cleanup_strings;
    }

    if (pid == 0) {
        /* Child process setup */
        close(exec_err_pipe[0]);
        if (g_serial_fd >= 0) close(g_serial_fd);
        if (g_sig_pipe[0] >= 0) close(g_sig_pipe[0]);
        if (g_sig_pipe[1] >= 0) close(g_sig_pipe[1]);

        sigset_t empty_mask;
        sigemptyset(&empty_mask);
        (void)sigprocmask(SIG_SETMASK, &empty_mask, NULL);
        signal(SIGINT, SIG_DFL);
        signal(SIGQUIT, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGPIPE, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        signal(SIGHUP, SIG_DFL);

        if (is_tty) {
            close(pty_master);
            if (setsid() < 0) {
                int err = errno;
                ssize_t ign = write(exec_err_pipe[1], &err, sizeof(err));
                (void)ign;
                _exit(126);
            }
            if (ioctl(pty_slave, TIOCSCTTY, 0) < 0) {
                int err = errno;
                ssize_t ign = write(exec_err_pipe[1], &err, sizeof(err));
                (void)ign;
                _exit(126);
            }
            if (dup2(pty_slave, STDIN_FILENO) < 0
                || dup2(pty_slave, STDOUT_FILENO) < 0
                || dup2(pty_slave, STDERR_FILENO) < 0) {
                int err = errno;
                ssize_t ign = write(exec_err_pipe[1], &err, sizeof(err));
                (void)ign;
                _exit(126);
            }
            if (pty_slave > STDERR_FILENO) {
                close(pty_slave);
            }
        } else {
            (void)setpgid(0, 0);
            close(out_pipe[0]);
            close(err_pipe[0]);
            int null_fd = open("/dev/null", O_RDONLY);
            if (null_fd < 0
                || dup2(null_fd, STDIN_FILENO) < 0
                || dup2(out_pipe[1], STDOUT_FILENO) < 0
                || dup2(err_pipe[1], STDERR_FILENO) < 0) {
                int err = errno;
                ssize_t ign = write(exec_err_pipe[1], &err, sizeof(err));
                (void)ign;
                _exit(126);
            }
            if (null_fd > STDERR_FILENO) close(null_fd);
            if (out_pipe[1] > STDERR_FILENO) close(out_pipe[1]);
            if (err_pipe[1] > STDERR_FILENO) close(err_pipe[1]);
        }

        if (cwd[0] != '\0' && chdir(cwd) != 0) {
            int err = errno;
            ssize_t ign = write(exec_err_pipe[1], &err, sizeof(err));
            (void)ign;
            _exit(126);
        }

        execve(argv[0], argv, envp);
        int exec_err = errno;
        ssize_t ign = write(exec_err_pipe[1], &exec_err, sizeof(exec_err));
        (void)ign;
        _exit(exec_err == ENOENT ? 127 : 126);
    }

    /* Parent supervisor */
    if (!is_tty) {
        (void)setpgid(pid, pid);
    }
    close(exec_err_pipe[1]);
    if (is_tty) {
        close(pty_slave);
    } else {
        close(out_pipe[1]);
        close(err_pipe[1]);
    }

    int child_exec_err = 0;
    ssize_t err_n;
    do {
        err_n = read(exec_err_pipe[0], &child_exec_err, sizeof(child_exec_err));
    } while (err_n < 0 && errno == EINTR);
    close(exec_err_pipe[0]);

    if (err_n == (ssize_t)sizeof(child_exec_err) && child_exec_err != 0) {
        int st = 0;
        (void)waitpid(pid, &st, 0);
        if (pty_master >= 0) close(pty_master);
        if (out_pipe[0] >= 0) close(out_pipe[0]);
        if (err_pipe[0] >= 0) close(err_pipe[0]);
        send_spawn_ack(handle_id, 0, child_exec_err, strerror(child_exec_err));
        goto cleanup_strings;
    }

    slot->active = 1;
    slot->is_tty = is_tty ? 1 : 0;
    slot->handle_id = handle_id;
    slot->pid = pid;
    slot->pgid = pid;
    slot->reaped = 0;
    slot->wait_status = 0;
    slot->kill_sent_after_reap = 0;
    slot->has_pending_input = 0;
    slot->in_len = 0;
    slot->in_off = 0;

    if (is_tty) {
        (void)set_nonblocking(pty_master);
        slot->in_fd = pty_master;
        slot->out_fd = pty_master;
        slot->err_fd = -1;
    } else {
        (void)set_nonblocking(out_pipe[0]);
        (void)set_nonblocking(err_pipe[0]);
        slot->in_fd = -1;
        slot->out_fd = out_pipe[0];
        slot->err_fd = err_pipe[0];
    }

    send_spawn_ack(handle_id, 1, (int32_t)pid, "");
    goto cleanup_strings;

bad_frame_envp:
    for (uint16_t i = 0; i < envc; i++) free(envp[i]);
    free(envp);
bad_frame_argv:
    for (uint16_t i = 0; i < argc; i++) free(argv[i]);
    free(argv);
    free(cwd);
    send_spawn_ack(handle_id, 0, EINVAL, "Malformed SPAWN payload");
    return;

cleanup_strings:
    for (uint16_t i = 0; i < envc; i++) free(envp[i]);
    free(envp);
    for (uint16_t i = 0; i < argc; i++) free(argv[i]);
    free(argv);
    free(cwd);
}

static void pump_slot_stdin(slot_t *s) {
    if (!s->active || !s->has_pending_input) return;
    if (s->in_fd < 0) {
        send_input_ack(s->handle_id, s->pending_input_seq, 0, EBADF, "TTY input fd is closed");
        s->has_pending_input = 0;
        s->in_len = 0;
        s->in_off = 0;
        return;
    }
    while (s->in_off < s->in_len) {
        ssize_t n = write(s->in_fd, s->in_buf + s->in_off, s->in_len - s->in_off);
        if (n > 0) {
            s->in_off += (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            return;
        } else {
            int err = errno;
            send_input_ack(s->handle_id, s->pending_input_seq, 0, err, strerror(err));
            s->has_pending_input = 0;
            s->in_len = 0;
            s->in_off = 0;
            return;
        }
    }
    uint32_t done_seq = s->pending_input_seq;
    s->has_pending_input = 0;
    s->in_len = 0;
    s->in_off = 0;
    send_input_ack(s->handle_id, done_seq, 1, 0, "");
}

static void handle_write_stdin(uint32_t handle_id, const uint8_t *payload, uint32_t len) {
    if (len < 4) return;
    uint32_t seq = read_u32_le(payload);
    const uint8_t *data = payload + 4;
    uint32_t data_len = len - 4;

    slot_t *s = find_slot_by_handle(handle_id);
    if (!s || s->reaped) {
        send_input_ack(handle_id, seq, 0, ESRCH, "Process is not running");
        return;
    }
    if (!s->is_tty || s->in_fd < 0) {
        send_input_ack(handle_id, seq, 0, EPIPE, "Stdin is closed on non-TTY process");
        return;
    }
    if (s->has_pending_input) {
        send_input_ack(handle_id, seq, 0, EBUSY, "Previous stdin write is still draining");
        return;
    }
    if (data_len > MAX_STDIN_QUEUE) {
        send_input_ack(handle_id, seq, 0, EMSGSIZE, "Stdin payload exceeds buffer limit");
        return;
    }
    if (data_len == 0) {
        send_input_ack(handle_id, seq, 1, 0, "");
        return;
    }
    memcpy(s->in_buf, data, data_len);
    s->in_len = data_len;
    s->in_off = 0;
    s->pending_input_seq = seq;
    s->has_pending_input = 1;
    pump_slot_stdin(s);
}

static void handle_kill(uint32_t handle_id) {
    slot_t *s = find_slot_by_handle(handle_id);
    if (!s) return;
    if (s->pgid > 1) {
        (void)kill(-s->pgid, SIGKILL);
    }
    if (s->pid > 1) {
        (void)kill(s->pid, SIGKILL);
    }
}

static void dispatch_frame(uint8_t tag, uint32_t handle_id, const uint8_t *payload, uint32_t len) {
    switch (tag) {
        case TAG_SPAWN:
            handle_spawn(handle_id, payload, len);
            break;
        case TAG_WRITE_STDIN:
            handle_write_stdin(handle_id, payload, len);
            break;
        case TAG_KILL:
            handle_kill(handle_id);
            break;
        case TAG_SYNC_FS: {
            uint32_t nonce = len >= 4 ? read_u32_le(payload) : 0;
            sync();
            uint8_t ack[4];
            write_u32_le(ack, nonce);
            enqueue_frame(TAG_SYNC_ACK, handle_id, ack, 4);
            break;
        }
        case TAG_PING: {
            uint32_t nonce = len >= 4 ? read_u32_le(payload) : 0;
            send_ready(nonce);
            break;
        }
        default:
            break;
    }
}

static void pump_serial_rx(void) {
    for (;;) {
        if (g_rx_len < sizeof(g_rx_buf)) {
            ssize_t n = read(g_serial_fd, g_rx_buf + g_rx_len, sizeof(g_rx_buf) - g_rx_len);
            if (n > 0) {
                g_rx_len += (size_t)n;
            } else if (n < 0 && errno == EINTR) {
                continue;
            } else {
                break;
            }
        } else {
            break;
        }
    }

    size_t consumed = 0;
    while (g_rx_len - consumed >= HEADER_LEN) {
        /* Resynchronize to [MAGIC_0, MAGIC_1] if boot noise ever appeared */
        if (g_rx_buf[consumed] != MAGIC_0 || g_rx_buf[consumed + 1] != MAGIC_1) {
            consumed++;
            continue;
        }
        uint8_t tag = g_rx_buf[consumed + 2];
        uint32_t handle_id = read_u32_le(g_rx_buf + consumed + 3);
        uint32_t payload_len = read_u32_le(g_rx_buf + consumed + 7);
        if (payload_len > MAX_FRAME_PAYLOAD) {
            /* Invalid length; advance past magic to resync */
            consumed += 2;
            continue;
        }
        if (g_rx_len - consumed < HEADER_LEN + (size_t)payload_len) {
            break;
        }
        dispatch_frame(tag, handle_id, g_rx_buf + consumed + HEADER_LEN, payload_len);
        consumed += HEADER_LEN + (size_t)payload_len;
    }

    if (consumed > 0) {
        if (consumed < g_rx_len) {
            memmove(g_rx_buf, g_rx_buf + consumed, g_rx_len - consumed);
        }
        g_rx_len -= consumed;
    }
}

static void drain_output_fd(slot_t *s, int is_stderr) {
    int fd = is_stderr ? s->err_fd : s->out_fd;
    if (fd < 0) return;

    uint8_t chunk[1 + OUTPUT_CHUNK_BYTES];
    chunk[0] = is_stderr ? 2u : 1u;

    for (int iter = 0; iter < 8; iter++) {
        ssize_t n = read(fd, chunk + 1, OUTPUT_CHUNK_BYTES);
        if (n > 0) {
            enqueue_frame(TAG_OUTPUT, s->handle_id, chunk, (uint32_t)(1 + n));
        } else if (n == 0) {
            if (is_stderr) {
                close_slot_err_fd(s);
            } else {
                close_slot_out_fd(s);
            }
            break;
        } else {
            if (errno == EINTR) {
                continue;
            }
            if (errno == EAGAIN || errno == EWOULDBLOCK) {
                break;
            }
            /* On Linux PTY master, slave EOF manifests as EIO */
            if (is_stderr) {
                close_slot_err_fd(s);
            } else {
                close_slot_out_fd(s);
            }
            break;
        }
    }
}

static void reap_children(void) {
    uint8_t drain_sig[64];
    while (read(g_sig_pipe[0], drain_sig, sizeof(drain_sig)) > 0) {}

    for (;;) {
        int status = 0;
        pid_t pid = waitpid(-1, &status, WNOHANG);
        if (pid <= 0) break;
        for (int i = 0; i < MAX_SLOTS; i++) {
            if (g_slots[i].active && !g_slots[i].reaped && g_slots[i].pid == pid) {
                g_slots[i].reaped = 1;
                g_slots[i].wait_status = status;
                g_slots[i].reaped_at_ms = monotonic_ms();
                /* Drain any immediately buffered bytes before deciding EOF */
                drain_output_fd(&g_slots[i], 0);
                drain_output_fd(&g_slots[i], 1);
                maybe_finalize_slot(&g_slots[i]);
                break;
            }
        }
    }
}

static void ensure_dir(const char *path, mode_t mode) {
    (void)mkdir(path, mode);
}

static void stage_dl_bin_tmpfs(void) {
    struct statfs sfs;
    if (statfs("/dl-bin", &sfs) == 0 && (unsigned long)sfs.f_type != 0x01021997UL) {
        return;
    }
    int src_fd = open("/dl-bin/dl-bash", O_RDONLY | O_CLOEXEC);
    if (src_fd < 0) {
        return;
    }
    DIR *dir = opendir("/dl-bin");
    if (!dir) {
        close(src_fd);
        return;
    }

    char *applets[256];
    size_t applet_count = 0;
    struct dirent *de;
    while ((de = readdir(dir)) != NULL) {
        if (strcmp(de->d_name, ".") == 0
            || strcmp(de->d_name, "..") == 0
            || strcmp(de->d_name, "dl-bash") == 0) {
            continue;
        }
        if (applet_count < sizeof(applets) / sizeof(applets[0])) {
            char *copy = strdup(de->d_name);
            if (copy) {
                applets[applet_count++] = copy;
            }
        }
    }
    closedir(dir);

    const size_t chunk_len = 262144u;
    uint8_t *buf = (uint8_t *)malloc(chunk_len);
    if (!buf) {
        for (size_t i = 0; i < applet_count; i++) free(applets[i]);
        close(src_fd);
        return;
    }

    /*
     * Stage `/dl-bin` into guest RAM (`tmpfs`) before snapshot capture so
     * `execve("/dl-bin/bash")` and all 96 pipeline applets execute directly
     * from guest page cache instead of faulting 35 MiB over `cache=none` 9p.
     */
    if (mount("tmpfs", "/dl-bin", "tmpfs", MS_NOSUID | MS_NODEV, "size=64m,mode=0755") == 0) {
        int dst_fd = open("/dl-bin/dl-bash", O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0755);
        int ok = (dst_fd >= 0);
        while (ok) {
            ssize_t r = read(src_fd, buf, chunk_len);
            if (r == 0) {
                break;
            }
            if (r < 0) {
                if (errno == EINTR) continue;
                ok = 0;
                break;
            }
            size_t off = 0;
            while (off < (size_t)r) {
                ssize_t w = write(dst_fd, buf + off, (size_t)r - off);
                if (w > 0) {
                    off += (size_t)w;
                } else if (w < 0 && errno == EINTR) {
                    continue;
                } else {
                    ok = 0;
                    break;
                }
            }
        }
        if (dst_fd >= 0) {
            if (ok && fchmod(dst_fd, 0755) != 0) {
                ok = 0;
            }
            if (close(dst_fd) != 0) {
                ok = 0;
            }
        }
        if (ok) {
            char link_path[320];
            for (size_t i = 0; i < applet_count; i++) {
                int n = snprintf(link_path, sizeof(link_path), "/dl-bin/%s", applets[i]);
                if (n > 0 && (size_t)n < sizeof(link_path)) {
                    (void)symlink("/dl-bin/dl-bash", link_path);
                }
            }
            (void)mount(
                NULL,
                "/dl-bin",
                NULL,
                MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV,
                NULL
            );
        } else {
            (void)umount2("/dl-bin", MNT_DETACH);
        }
    }

    free(buf);
    for (size_t i = 0; i < applet_count; i++) free(applets[i]);
    close(src_fd);
}

static void load_ko(const char *path) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return;
    (void)syscall(SYS_finit_module, fd, "", 0);
    close(fd);
}

static void bootstrap_guest_init(void) {
    umask(0022);
    ensure_dir("/proc", 0555);
    ensure_dir("/sys", 0555);
    ensure_dir("/dev", 0755);
    (void)mount("proc", "/proc", "proc", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL);
    (void)mount("sysfs", "/sys", "sysfs", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL);
    (void)mount("devtmpfs", "/dev", "devtmpfs", MS_NOSUID, "mode=0755");
    ensure_dir("/dev/pts", 0755);
    ensure_dir("/dev/shm", 01777);
    ensure_dir("/tmp", 01777);
    (void)mount("devpts", "/dev/pts", "devpts", MS_NOSUID | MS_NOEXEC, "gid=5,mode=620,ptmxmode=666");
    (void)mount("tmpfs", "/dev/shm", "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777");
    (void)mount("tmpfs", "/tmp", "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777");

    /* Load virtio-9p and virtio-net modules directly without shell/insmod forks */
    static const char *const kmods[] = {
        "/lib/modules/netfs.ko",
        "/lib/modules/9pnet.ko",
        "/lib/modules/9pnet_virtio.ko",
        "/lib/modules/9p.ko",
        "/lib/modules/failover.ko",
        "/lib/modules/net_failover.ko",
        "/lib/modules/virtio_net.ko",
        "/lib/modules/af_packet.ko",
    };
    for (size_t i = 0; i < sizeof(kmods) / sizeof(kmods[0]); i++) {
        load_ko(kmods[i]);
    }

    /* Permit dl-bash thread stack reservation without ENOMEM */
    int oc = open("/proc/sys/vm/overcommit_memory", O_WRONLY | O_CLOEXEC);
    if (oc >= 0) {
        ssize_t ign = write(oc, "1\n", 2);
        (void)ign;
        close(oc);
    }

    (void)sethostname("daat-locus", 10);

    ensure_dir("/workspace", 0755);
    ensure_dir("/root", 0700);
    ensure_dir("/dl-bin", 0755);
    ensure_dir("/dl-port", 0755);

    /*
     * Always mount `host9p` (`virtio-9p`) with `cache=none` so host `/workspace`,
     * `/root`, and `/dl-port/<token>` RPC replies stay coherent even when
     * `/dl-bin/dl-bash` is pre-staged directly in `initramfs` `tmpfs`.
     * Expose `/workspace` as a symlink to `/mnt/host9p/workspace` so host-side
     * switches between a general directory and a `/root/<project>` symlink
     * take effect immediately without a pinned Linux `MS_BIND` dentry.
     */
    ensure_dir("/mnt", 0755);
    ensure_dir("/mnt/host9p", 0755);
    if (mount("host9p", "/mnt/host9p", "9p", 0,
              "trans=virtio,version=9p2000.L,cache=none,msize=65536,access=any") == 0
        || errno == EBUSY) {
        ensure_dir("/mnt/host9p/workspace", 0755);
        ensure_dir("/mnt/host9p/root", 0700);
        ensure_dir("/mnt/host9p/dl-port", 0755);
        ensure_dir("/root", 0700);
        ensure_dir("/dl-port", 0755);
        (void)mount("/mnt/host9p/root", "/root", NULL, MS_BIND, NULL);
        (void)mount("/mnt/host9p/dl-port", "/dl-port", NULL, MS_BIND, NULL);
        struct stat ws_st;
        if (lstat("/workspace", &ws_st) == 0 && !S_ISLNK(ws_st.st_mode)) {
            if (S_ISDIR(ws_st.st_mode)) {
                (void)rmdir("/workspace");
            } else {
                (void)unlink("/workspace");
            }
        }
        (void)symlink("/mnt/host9p/workspace", "/workspace");
    }

    struct stat st;
    if (stat("/dl-bin/dl-bash", &st) != 0 && stat("/mnt/host9p/dl-bin/dl-bash", &st) == 0) {
        ensure_dir("/dl-bin", 0755);
        (void)mount("/mnt/host9p/dl-bin", "/dl-bin", NULL, MS_BIND, NULL);
    }

    stage_dl_bin_tmpfs();

    /* Bring up loopback and virtio-net eth0 via a single shell invocation */
    pid_t net_pid = fork();
    if (net_pid == 0) {
        char *const args[] = {
            "/bin/sh",
            "-c",
            "/bin/busybox ip link set lo up 2>/dev/null || true; "
            "/bin/busybox ip addr add 192.168.86.100/24 dev eth0 2>/dev/null || true; "
            "/bin/busybox ip link set eth0 up 2>/dev/null || true; "
            "/bin/busybox ip route add default via 192.168.86.1 2>/dev/null || true",
            NULL,
        };
        execv("/bin/sh", args);
        _exit(127);
    } else if (net_pid > 0) {
        while (waitpid(net_pid, NULL, 0) < 0 && errno == EINTR) {}
    }
}

static int open_raw_serial(const char *device) {
    int fd = open(device, O_RDWR | O_NOCTTY | O_CLOEXEC);
    if (fd < 0) return -1;
    struct termios tio;
    if (tcgetattr(fd, &tio) == 0) {
        cfmakeraw(&tio);
        cfsetispeed(&tio, B115200);
        cfsetospeed(&tio, B115200);
        tio.c_cflag |= (CLOCAL | CREAD | CS8);
        tio.c_cc[VMIN] = 1;
        tio.c_cc[VTIME] = 0;
        (void)tcsetattr(fd, TCSANOW, &tio);
    }
    (void)set_nonblocking(fd);
    return fd;
}

int main(int argc, char **argv) {
    const char *serial_dev = "/dev/ttyS0";
    int force_init = (getpid() == 1);
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--init") == 0) {
            force_init = 1;
        } else if (strcmp(argv[i], "--serial") == 0 && i + 1 < argc) {
            serial_dev = argv[++i];
        }
    }

    if (force_init) {
        bootstrap_guest_init();
    }

    for (int i = 0; i < MAX_SLOTS; i++) {
        g_slots[i].active = 0;
        g_slots[i].in_fd = -1;
        g_slots[i].out_fd = -1;
        g_slots[i].err_fd = -1;
    }

    signal(SIGPIPE, SIG_IGN);
    if (pipe2(g_sig_pipe, O_CLOEXEC | O_NONBLOCK) != 0) {
        return 1;
    }
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = sigchld_handler;
    sa.sa_flags = SA_RESTART | SA_NOCLDSTOP;
    sigemptyset(&sa.sa_mask);
    if (sigaction(SIGCHLD, &sa, NULL) != 0) {
        return 1;
    }

    g_serial_fd = open_raw_serial(serial_dev);
    if (g_serial_fd < 0) {
        return 1;
    }

    /* Announce cold-boot / snapshot readiness (`nonce = 0`). */
    send_ready(0);

    for (;;) {
        struct pollfd pfds[2 + MAX_SLOTS * 3];
        int slot_map[2 + MAX_SLOTS * 3];
        int role_map[2 + MAX_SLOTS * 3]; /* 1=out, 2=err, 3=in */
        nfds_t nfds = 0;

        pfds[nfds].fd = g_serial_fd;
        pfds[nfds].events = POLLIN | (g_tx_len > 0 ? POLLOUT : 0);
        pfds[nfds].revents = 0;
        slot_map[nfds] = -1;
        role_map[nfds] = 0;
        nfds++;

        pfds[nfds].fd = g_sig_pipe[0];
        pfds[nfds].events = POLLIN;
        pfds[nfds].revents = 0;
        slot_map[nfds] = -2;
        role_map[nfds] = 0;
        nfds++;

        int timeout_ms = -1;
        int64_t now_ms = monotonic_ms();

        for (int i = 0; i < MAX_SLOTS; i++) {
            slot_t *s = &g_slots[i];
            if (!s->active) continue;

            if (s->reaped && (s->out_fd >= 0 || s->err_fd >= 0)) {
                int64_t elapsed = now_ms - s->reaped_at_ms;
                if (elapsed >= POST_EXIT_DRAIN_MS) {
                    if (!s->kill_sent_after_reap) {
                        s->kill_sent_after_reap = 1;
                        if (s->pgid > 1) (void)kill(-s->pgid, SIGKILL);
                    }
                    drain_output_fd(s, 0);
                    drain_output_fd(s, 1);
                    close_slot_out_fd(s);
                    close_slot_err_fd(s);
                    maybe_finalize_slot(s);
                    continue;
                } else {
                    int rem = (int)(POST_EXIT_DRAIN_MS - elapsed);
                    if (timeout_ms < 0 || rem < timeout_ms) {
                        timeout_ms = rem;
                    }
                }
            }

            if (s->out_fd >= 0) {
                short ev = POLLIN;
                if (s->has_pending_input && s->in_fd == s->out_fd) {
                    ev |= POLLOUT;
                }
                pfds[nfds].fd = s->out_fd;
                pfds[nfds].events = ev;
                pfds[nfds].revents = 0;
                slot_map[nfds] = i;
                role_map[nfds] = 1;
                nfds++;
            } else if (s->has_pending_input && s->in_fd >= 0) {
                pfds[nfds].fd = s->in_fd;
                pfds[nfds].events = POLLOUT;
                pfds[nfds].revents = 0;
                slot_map[nfds] = i;
                role_map[nfds] = 3;
                nfds++;
            }

            if (s->err_fd >= 0) {
                pfds[nfds].fd = s->err_fd;
                pfds[nfds].events = POLLIN;
                pfds[nfds].revents = 0;
                slot_map[nfds] = i;
                role_map[nfds] = 2;
                nfds++;
            }
        }

        int ready = poll(pfds, nfds, timeout_ms);
        if (ready < 0) {
            if (errno == EINTR) {
                reap_children();
                continue;
            }
            continue;
        }

        if (pfds[0].revents & POLLOUT) {
            flush_tx();
        }
        if (pfds[0].revents & POLLIN) {
            pump_serial_rx();
        }

        for (nfds_t k = 2; k < nfds; k++) {
            short rev = pfds[k].revents;
            if (rev == 0) continue;
            int idx = slot_map[k];
            if (idx < 0 || !g_slots[idx].active) continue;
            slot_t *s = &g_slots[idx];

            if (role_map[k] == 1) {
                if (rev & POLLOUT) {
                    pump_slot_stdin(s);
                }
                if (rev & (POLLIN | POLLHUP | POLLERR)) {
                    drain_output_fd(s, 0);
                }
            } else if (role_map[k] == 2) {
                if (rev & (POLLIN | POLLHUP | POLLERR)) {
                    drain_output_fd(s, 1);
                }
            } else if (role_map[k] == 3) {
                if (rev & (POLLOUT | POLLHUP | POLLERR)) {
                    pump_slot_stdin(s);
                }
            }
            maybe_finalize_slot(s);
        }

        if (pfds[1].revents & POLLIN) {
            reap_children();
        }
        if (g_tx_len > 0) {
            flush_tx();
        }
    }
}

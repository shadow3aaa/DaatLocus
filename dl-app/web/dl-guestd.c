/*
 * DaatLocus In-Browser Linux Guest Supervisor (`dl-guestd.c`).
 *
 * Cross-compiled to static `x86_64-unknown-linux-musl` by `dl-app/web/prepare.py`
 * and executed as PID 1 inside the 64-bit `qemu-system-x86_64.wasm` Linux VM on
 * `/dev/ttyS0`.
 *
 * Architecture:
 * - Zero-fork init: configures `lo`, `eth0` (192.168.86.100/24), and default route
 *   (192.168.86.1) via `AF_INET` ioctls, initializes and enables ephemeral SSD swap
 *   on `/dev/vdb` (`SWAPSPACE2`, `SWAP_FLAG_DISCARD`, no `zram`), mounts the
 *   persistent 32 GiB `ext4` virtual SSD on `/dev/vda`, stages `/dl-bin` into RAM
 *   `tmpfs`, binds `host9p/dl-port` strictly for `/dl-port` tool RPC, and pivots
 *   root cleanly via `MS_MOVE` + `chroot` before re-execing `--post-switch`.
 * - Process spawning uses `vfork()` (async-signal-safe child path, zero page-table
 *   duplication) for `MAX_SLOTS = 16` concurrent pipe/PTY handles.
 * - Direct C control RPCs (`TAG_TRIM_FS`, `TAG_SWITCH_WORKSPACE`, `TAG_LIST_DIRS`,
 *   `TAG_MKDIR`, `TAG_READ_FILE`) execute in-process with zero forks.
 *
 * Formal contract guarantees (`backend/lean/DL/Terminal.lean`):
 * - `tty = 0` (`PlatformAssumptions.nativePipes`): fd 0 = `/dev/null`,
 *   fd 1 & fd 2 = independent `pipe2`, `setpgid(0, 0)`.
 * - `tty = 1` (`PlatformAssumptions.nativeTty` & `inputRelay`): real Linux
 *   kernel Unix98 PTY (`/dev/ptmx` -> `/dev/pts/N`), `setsid()`, `TIOCSCTTY`,
 *   non-blocking `POLLIN` + `POLLOUT` pump.
 * - `PlatformAssumptions.liveRelay`: emits `0x83 TAG_OUTPUT` immediately upon
 *   `poll()` readiness.
 * - `PlatformAssumptions.drainTruthful` & `exitTruthful`: `0x84 TAG_EXIT` is
 *   never emitted until `waitpid` has reaped the child AND stdout/stderr/PTY fds
 *   reached EOF (with 150 ms post-exit process-group reclamation).
 */

#define _GNU_SOURCE

#include <arpa/inet.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/fs.h>
#include <net/if.h>
#include <net/route.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/resource.h>
#include <sys/socket.h>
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
#define MAX_READ_FILE_BYTES 60000u

/* Host -> Guest frame tags */
#define TAG_SPAWN            0x01u
#define TAG_WRITE_STDIN      0x02u
#define TAG_KILL             0x03u
#define TAG_SYNC_FS          0x04u
#define TAG_PING             0x05u
#define TAG_TRIM_FS          0x06u
#define TAG_SWITCH_WORKSPACE 0x07u
#define TAG_LIST_DIRS        0x08u
#define TAG_MKDIR            0x09u
#define TAG_READ_FILE        0x0Au

/* Guest -> Host frame tags */
#define TAG_READY            0x80u
#define TAG_SPAWN_ACK        0x81u
#define TAG_INPUT_ACK        0x82u
#define TAG_OUTPUT           0x83u
#define TAG_EXIT             0x84u
#define TAG_SYNC_ACK         0x85u
#define TAG_TRIM_ACK         0x86u
#define TAG_WORKSPACE_ACK    0x87u
#define TAG_DIRS_ACK         0x88u
#define TAG_MKDIR_ACK        0x89u
#define TAG_FILE_ACK         0x8Au
#define TAG_BOOT_STAGE       0x8Bu
#define BOOT_STAGE_EXT4_MOUNT_FAILED 0xFFu

#ifndef SWAP_FLAG_DISCARD
#define SWAP_FLAG_DISCARD 0x10000
#endif

typedef struct {
    int active;
    int is_tty;
    uint32_t handle_id;
    pid_t pid;
    pid_t pgid;
    int in_fd;
    int out_fd;
    int err_fd;
    int reaped;
    int wait_status;
    int kill_sent_after_reap;
    int64_t reaped_at_ms;

    int has_pending_input;
    uint32_t pending_input_seq;
    size_t in_len;
    size_t in_off;
    uint8_t in_buf[MAX_STDIN_QUEUE];
} slot_t;

static slot_t g_slots[MAX_SLOTS];
static int g_serial_fd = -1;
static int g_sig_pipe[2] = {-1, -1};

static uint8_t g_tx_buf[262144];
static size_t g_tx_len = 0;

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

static void write_u64_le(uint8_t *dst, uint64_t v) {
    write_u32_le(dst, (uint32_t)(v & 0xFFFFFFFFu));
    write_u32_le(dst + 4, (uint32_t)((v >> 32) & 0xFFFFFFFFu));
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

static void send_status_text_frame(uint8_t tag, uint32_t nonce, uint8_t ok, const char *text) {
    size_t text_len = text ? strlen(text) : 0;
    if (text_len > MAX_FRAME_PAYLOAD - 5u) {
        text_len = MAX_FRAME_PAYLOAD - 5u;
    }
    uint8_t *buf = (uint8_t *)malloc(5u + text_len);
    if (!buf) {
        uint8_t small[5];
        write_u32_le(small, nonce);
        small[4] = 0;
        enqueue_frame(tag, 0, small, sizeof(small));
        return;
    }
    write_u32_le(buf, nonce);
    buf[4] = ok;
    if (text_len > 0) {
        memcpy(buf + 5, text, text_len);
    }
    enqueue_frame(tag, 0, buf, (uint32_t)(5u + text_len));
    free(buf);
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

static int open_unix98_pty(int *master_out, int *slave_out, uint16_t cols, uint16_t rows) {
    int master = posix_openpt(O_RDWR | O_NOCTTY | O_CLOEXEC);
    if (master < 0) return -1;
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

static void write_exec_err_and_exit(int pipe_fd, int err_code, int exit_code) {
    ssize_t ign = write(pipe_fd, &err_code, sizeof(err_code));
    (void)ign;
    _exit(exit_code);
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

    /* Pre-initialize structs on parent stack before vfork() so child mutates nothing. */
    sigset_t empty_mask;
    sigemptyset(&empty_mask);
    struct rlimit stack_lim;
    stack_lim.rlim_cur = 32u * 1024u * 1024u;
    stack_lim.rlim_max = 32u * 1024u * 1024u;

    int serial_fd_copy = g_serial_fd;
    int sig_r_copy = g_sig_pipe[0];
    int sig_w_copy = g_sig_pipe[1];

    /* Use vfork() to skip dup_mmap() page-table copy; child calls only raw syscalls + execve/_exit. */
    pid_t pid = vfork();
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
        close(exec_err_pipe[0]);
        if (serial_fd_copy >= 0) close(serial_fd_copy);
        if (sig_r_copy >= 0) close(sig_r_copy);
        if (sig_w_copy >= 0) close(sig_w_copy);

        (void)sigprocmask(SIG_SETMASK, &empty_mask, NULL);
        signal(SIGINT, SIG_DFL);
        signal(SIGQUIT, SIG_DFL);
        signal(SIGTERM, SIG_DFL);
        signal(SIGPIPE, SIG_DFL);
        signal(SIGCHLD, SIG_DFL);
        signal(SIGHUP, SIG_DFL);
        (void)setrlimit(RLIMIT_STACK, &stack_lim);

        if (is_tty) {
            close(pty_master);
            if (setsid() < 0) {
                write_exec_err_and_exit(exec_err_pipe[1], errno, 126);
            }
            if (ioctl(pty_slave, TIOCSCTTY, 0) < 0) {
                write_exec_err_and_exit(exec_err_pipe[1], errno, 126);
            }
            if (dup2(pty_slave, STDIN_FILENO) < 0
                || dup2(pty_slave, STDOUT_FILENO) < 0
                || dup2(pty_slave, STDERR_FILENO) < 0) {
                write_exec_err_and_exit(exec_err_pipe[1], errno, 126);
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
                write_exec_err_and_exit(exec_err_pipe[1], errno, 126);
            }
            if (null_fd > STDERR_FILENO) close(null_fd);
            if (out_pipe[1] > STDERR_FILENO) close(out_pipe[1]);
            if (err_pipe[1] > STDERR_FILENO) close(err_pipe[1]);
        }

        if (cwd[0] != '\0' && chdir(cwd) != 0) {
            write_exec_err_and_exit(exec_err_pipe[1], errno, 126);
        }

        execve(argv[0], argv, envp);
        int exec_err = errno;
        write_exec_err_and_exit(exec_err_pipe[1], exec_err, exec_err == ENOENT ? 127 : 126);
    }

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

static int is_safe_rel_subpath(const char *s, int require_nonempty) {
    if (!s) return 0;
    if (require_nonempty && s[0] == '\0') return 0;
    if (s[0] == '/') return 0;
    const char *p = s;
    while (*p != '\0') {
        if (*p == '\\' || *p == ':') return 0;
        const char *seg = p;
        while (*p != '\0' && *p != '/') p++;
        size_t seg_len = (size_t)(p - seg);
        if (seg_len == 1 && seg[0] == '.') return 0;
        if (seg_len == 2 && seg[0] == '.' && seg[1] == '.') return 0;
        if (*p == '/') p++;
    }
    return 1;
}

static int mkdir_p(const char *path, mode_t mode) {
    char tmp[1024];
    size_t len = strlen(path);
    if (len == 0 || len >= sizeof(tmp)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    memcpy(tmp, path, len + 1);
    for (char *p = tmp + 1; *p != '\0'; p++) {
        if (*p == '/') {
            *p = '\0';
            if (mkdir(tmp, mode) != 0 && errno != EEXIST) {
                return -1;
            }
            *p = '/';
        }
    }
    if (mkdir(tmp, mode) != 0 && errno != EEXIST) {
        return -1;
    }
    return 0;
}

static void handle_trim_fs(const uint8_t *payload, uint32_t len) {
    uint32_t nonce = len >= 4 ? read_u32_le(payload) : 0;
    uint8_t resp[13];
    write_u32_le(resp, nonce);
    resp[4] = 0;
    write_u64_le(resp + 5, 0);

    int fd = open("/", O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        (void)syncfs(fd);
        struct fstrim_range range;
        memset(&range, 0, sizeof(range));
        range.start = 0;
        range.len = UINT64_MAX;
        range.minlen = 4096;
        if (ioctl(fd, FITRIM, &range) == 0) {
            resp[4] = 1;
            write_u64_le(resp + 5, (uint64_t)range.len);
        }
        close(fd);
    }
    enqueue_frame(TAG_TRIM_ACK, 0, resp, sizeof(resp));
}

static void handle_switch_workspace(const uint8_t *payload, uint32_t len) {
    if (len < 6) return;
    uint32_t nonce = read_u32_le(payload);
    uint16_t spec_len = read_u16_le(payload + 4);
    if (6u + spec_len > len || spec_len == 0 || spec_len > 768) {
        send_status_text_frame(TAG_WORKSPACE_ACK, nonce, 0, "Invalid workspace path");
        return;
    }
    char spec[800];
    memcpy(spec, payload + 6, spec_len);
    spec[spec_len] = '\0';
    if (memchr(spec, '\0', spec_len) != NULL || strchr(spec, '\\') != NULL || strchr(spec, ':') != NULL) {
        send_status_text_frame(TAG_WORKSPACE_ACK, nonce, 0, "Invalid workspace path");
        return;
    }

    char target[1024];
    if (strcmp(spec, "/root") == 0) {
        snprintf(target, sizeof(target), "/root");
    } else if (strncmp(spec, "/root/", 6) == 0) {
        const char *rel = spec + 6;
        if (!is_safe_rel_subpath(rel, 1)) {
            send_status_text_frame(TAG_WORKSPACE_ACK, nonce, 0, "Invalid workspace path");
            return;
        }
        snprintf(target, sizeof(target), "/root/%s", rel);
    } else {
        if (strchr(spec, '/') != NULL || strcmp(spec, ".") == 0 || strcmp(spec, "..") == 0) {
            send_status_text_frame(TAG_WORKSPACE_ACK, nonce, 0, "Invalid workspace name");
            return;
        }
        snprintf(target, sizeof(target), "/workspaces/%s", spec);
    }

    if (mkdir_p(target, 0755) != 0) {
        send_status_text_frame(TAG_WORKSPACE_ACK, nonce, 0, strerror(errno));
        return;
    }

    struct stat ws_st;
    if (lstat("/workspace", &ws_st) == 0 && !S_ISLNK(ws_st.st_mode)) {
        if (S_ISDIR(ws_st.st_mode)) {
            (void)rmdir("/workspace");
        } else {
            (void)unlink("/workspace");
        }
    }
    (void)unlink("/workspace.tmp");
    if (symlink(target, "/workspace.tmp") != 0) {
        send_status_text_frame(TAG_WORKSPACE_ACK, nonce, 0, strerror(errno));
        return;
    }
    if (rename("/workspace.tmp", "/workspace") != 0) {
        int err = errno;
        (void)unlink("/workspace.tmp");
        send_status_text_frame(TAG_WORKSPACE_ACK, nonce, 0, strerror(err));
        return;
    }
    send_status_text_frame(TAG_WORKSPACE_ACK, nonce, 1, "");
}

static int compare_str_ptr(const void *a, const void *b) {
    const char *sa = *(const char *const *)a;
    const char *sb = *(const char *const *)b;
    return strcmp(sa, sb);
}

static void handle_list_dirs(const uint8_t *payload, uint32_t len) {
    if (len < 6) return;
    uint32_t nonce = read_u32_le(payload);
    uint16_t rel_len = read_u16_le(payload + 4);
    if (6u + rel_len > len || rel_len > 768) {
        send_status_text_frame(TAG_DIRS_ACK, nonce, 0, "Invalid guest directory");
        return;
    }
    char rel[800];
    memcpy(rel, payload + 6, rel_len);
    rel[rel_len] = '\0';
    if (memchr(rel, '\0', rel_len) != NULL || !is_safe_rel_subpath(rel, 0)) {
        send_status_text_frame(TAG_DIRS_ACK, nonce, 0, "Invalid guest directory");
        return;
    }

    char target[1024];
    if (rel[0] == '\0') {
        snprintf(target, sizeof(target), "/root");
    } else {
        snprintf(target, sizeof(target), "/root/%s", rel);
    }

    DIR *dir = opendir(target);
    if (!dir) {
        send_status_text_frame(TAG_DIRS_ACK, nonce, 0, strerror(errno));
        return;
    }

    size_t cap = 64, count = 0;
    char **names = (char **)malloc(cap * sizeof(char *));
    if (!names) {
        closedir(dir);
        send_status_text_frame(TAG_DIRS_ACK, nonce, 0, "Out of memory");
        return;
    }

    struct dirent *de;
    char child[1400];
    while ((de = readdir(dir)) != NULL) {
        const char *name = de->d_name;
        if (strcmp(name, ".") == 0 || strcmp(name, "..") == 0
            || strchr(name, '/') != NULL || strchr(name, ':') != NULL) {
            continue;
        }
        int n = snprintf(child, sizeof(child), "%s/%s", target, name);
        if (n <= 0 || (size_t)n >= sizeof(child)) continue;
        struct stat st;
        if (lstat(child, &st) != 0 || !S_ISDIR(st.st_mode)) continue;
        if (count == cap) {
            size_t next_cap = cap * 2;
            char **next = (char **)realloc(names, next_cap * sizeof(char *));
            if (!next) break;
            names = next;
            cap = next_cap;
        }
        char *dup = strdup(name);
        if (dup) names[count++] = dup;
    }
    closedir(dir);

    if (count > 1) {
        qsort(names, count, sizeof(char *), compare_str_ptr);
    }

    size_t total = 0;
    for (size_t i = 0; i < count; i++) {
        size_t nl = strlen(names[i]);
        if (total + nl + 1 > MAX_FRAME_PAYLOAD - 16u) break;
        total += nl + 1;
    }
    char *joined = (char *)malloc(total + 1);
    if (!joined) {
        for (size_t i = 0; i < count; i++) free(names[i]);
        free(names);
        send_status_text_frame(TAG_DIRS_ACK, nonce, 0, "Out of memory");
        return;
    }
    size_t off = 0;
    for (size_t i = 0; i < count; i++) {
        size_t nl = strlen(names[i]);
        if (off + nl + 1 > total) break;
        memcpy(joined + off, names[i], nl);
        off += nl;
        joined[off++] = '\n';
    }
    if (off > 0) off--;
    joined[off] = '\0';

    send_status_text_frame(TAG_DIRS_ACK, nonce, 1, joined);
    free(joined);
    for (size_t i = 0; i < count; i++) free(names[i]);
    free(names);
}

static void handle_mkdir(const uint8_t *payload, uint32_t len) {
    if (len < 6) return;
    uint32_t nonce = read_u32_le(payload);
    uint16_t rel_len = read_u16_le(payload + 4);
    if (6u + rel_len > len || rel_len == 0 || rel_len > 768) {
        send_status_text_frame(TAG_MKDIR_ACK, nonce, 0, "Invalid directory name");
        return;
    }
    char rel[800];
    memcpy(rel, payload + 6, rel_len);
    rel[rel_len] = '\0';
    if (memchr(rel, '\0', rel_len) != NULL || !is_safe_rel_subpath(rel, 1)) {
        send_status_text_frame(TAG_MKDIR_ACK, nonce, 0, "Invalid directory name");
        return;
    }

    char target[1024];
    snprintf(target, sizeof(target), "/root/%s", rel);
    char parent[1024];
    snprintf(parent, sizeof(parent), "%s", target);
    char *slash = strrchr(parent, '/');
    if (slash && slash != parent) {
        *slash = '\0';
    }
    struct stat st;
    if (stat(parent, &st) != 0 || !S_ISDIR(st.st_mode)) {
        send_status_text_frame(TAG_MKDIR_ACK, nonce, 0, "Parent directory not found");
        return;
    }
    if (lstat(target, &st) == 0) {
        send_status_text_frame(TAG_MKDIR_ACK, nonce, 0, "Directory already exists");
        return;
    }
    if (mkdir(target, 0755) != 0) {
        send_status_text_frame(TAG_MKDIR_ACK, nonce, 0, strerror(errno));
        return;
    }
    send_status_text_frame(TAG_MKDIR_ACK, nonce, 1, "");
}

static void handle_read_file(const uint8_t *payload, uint32_t len) {
    if (len < 7) return;
    uint32_t nonce = read_u32_le(payload);
    uint8_t drop_caches = payload[4];
    uint16_t path_len = read_u16_le(payload + 5);
    if (7u + path_len > len || path_len == 0 || path_len > 768) {
        uint8_t fail[5];
        write_u32_le(fail, nonce);
        fail[4] = 0;
        enqueue_frame(TAG_FILE_ACK, 0, fail, sizeof(fail));
        return;
    }
    char path[800];
    memcpy(path, payload + 7, path_len);
    path[path_len] = '\0';

    if (drop_caches) {
        sync();
        int dcfd = open("/proc/sys/vm/drop_caches", O_WRONLY | O_CLOEXEC);
        if (dcfd >= 0) {
            ssize_t ign = write(dcfd, "3\n", 2);
            (void)ign;
            close(dcfd);
        }
    }

    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        uint8_t fail[5];
        write_u32_le(fail, nonce);
        fail[4] = 0;
        enqueue_frame(TAG_FILE_ACK, 0, fail, sizeof(fail));
        return;
    }

    uint8_t *buf = (uint8_t *)malloc(5u + MAX_READ_FILE_BYTES);
    if (!buf) {
        close(fd);
        uint8_t fail[5];
        write_u32_le(fail, nonce);
        fail[4] = 0;
        enqueue_frame(TAG_FILE_ACK, 0, fail, sizeof(fail));
        return;
    }

    size_t got = 0;
    while (got < MAX_READ_FILE_BYTES) {
        ssize_t n = read(fd, buf + 5u + got, MAX_READ_FILE_BYTES - got);
        if (n > 0) {
            got += (size_t)n;
        } else if (n < 0 && errno == EINTR) {
            continue;
        } else {
            break;
        }
    }
    close(fd);

    write_u32_le(buf, nonce);
    buf[4] = 1;
    enqueue_frame(TAG_FILE_ACK, 0, buf, (uint32_t)(5u + got));
    free(buf);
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
        case TAG_TRIM_FS:
            handle_trim_fs(payload, len);
            break;
        case TAG_SWITCH_WORKSPACE:
            handle_switch_workspace(payload, len);
            break;
        case TAG_LIST_DIRS:
            handle_list_dirs(payload, len);
            break;
        case TAG_MKDIR:
            handle_mkdir(payload, len);
            break;
        case TAG_READ_FILE:
            handle_read_file(payload, len);
            break;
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
        if (g_rx_buf[consumed] != MAGIC_0 || g_rx_buf[consumed + 1] != MAGIC_1) {
            consumed++;
            continue;
        }
        uint8_t tag = g_rx_buf[consumed + 2];
        uint32_t handle_id = read_u32_le(g_rx_buf + consumed + 3);
        uint32_t payload_len = read_u32_le(g_rx_buf + consumed + 7);
        if (payload_len > MAX_FRAME_PAYLOAD) {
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
            if (is_stderr) close_slot_err_fd(s);
            else close_slot_out_fd(s);
            break;
        } else {
            if (errno == EINTR) continue;
            if (errno == EAGAIN || errno == EWOULDBLOCK) break;
            if (is_stderr) close_slot_err_fd(s);
            else close_slot_out_fd(s);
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

static void write_small_file(const char *path, const char *content, mode_t mode) {
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, mode);
    if (fd < 0) return;
    size_t len = strlen(content);
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, content + off, len - off);
        if (n > 0) off += (size_t)n;
        else if (n < 0 && errno == EINTR) continue;
        else break;
    }
    close(fd);
}

static int copy_single_file(const char *src, const char *dst, mode_t mode, int overwrite) {
    struct stat st;
    if (!overwrite && lstat(dst, &st) == 0) {
        return 0;
    }
    int sfd = open(src, O_RDONLY | O_CLOEXEC);
    if (sfd < 0) return -1;
    int dfd = open(dst, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, mode & 07777);
    if (dfd < 0) {
        close(sfd);
        return -1;
    }
    uint8_t buf[65536];
    int ok = 1;
    for (;;) {
        ssize_t r = read(sfd, buf, sizeof(buf));
        if (r == 0) break;
        if (r < 0) {
            if (errno == EINTR) continue;
            ok = 0;
            break;
        }
        size_t off = 0;
        while (off < (size_t)r) {
            ssize_t w = write(dfd, buf + off, (size_t)r - off);
            if (w > 0) off += (size_t)w;
            else if (w < 0 && errno == EINTR) continue;
            else {
                ok = 0;
                break;
            }
        }
        if (!ok) break;
    }
    if (ok) (void)fchmod(dfd, mode & 07777);
    close(dfd);
    close(sfd);
    return ok ? 0 : -1;
}

static void copy_tree_recursive(const char *src, const char *dst, int overwrite) {
    struct stat st;
    if (lstat(src, &st) != 0) return;

    if (S_ISLNK(st.st_mode)) {
        char link_target[1024];
        ssize_t n = readlink(src, link_target, sizeof(link_target) - 1);
        if (n > 0) {
            link_target[n] = '\0';
            if (overwrite) (void)unlink(dst);
            (void)symlink(link_target, dst);
        }
        return;
    }
    if (S_ISREG(st.st_mode)) {
        (void)copy_single_file(src, dst, st.st_mode, overwrite);
        return;
    }
    if (!S_ISDIR(st.st_mode)) {
        return;
    }

    (void)mkdir(dst, st.st_mode & 07777);
    (void)chmod(dst, st.st_mode & 07777);

    DIR *dir = opendir(src);
    if (!dir) return;
    struct dirent *de;
    char spath[1400];
    char dpath[1400];
    while ((de = readdir(dir)) != NULL) {
        if (strcmp(de->d_name, ".") == 0 || strcmp(de->d_name, "..") == 0) continue;
        int sn = snprintf(spath, sizeof(spath), "%s/%s", src, de->d_name);
        int dn = snprintf(dpath, sizeof(dpath), "%s/%s", dst, de->d_name);
        if (sn > 0 && dn > 0 && (size_t)sn < sizeof(spath) && (size_t)dn < sizeof(dpath)) {
            copy_tree_recursive(spath, dpath, overwrite);
        }
    }
    closedir(dir);
}

static void stage_dl_bin_tmpfs_at(const char *target_dir) {
    struct statfs sfs;
    if (statfs(target_dir, &sfs) == 0 && (unsigned long)sfs.f_type == 0x01021994UL) {
        return;
    }
    DIR *dir = opendir("/dl-bin");
    if (!dir) return;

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
            if (copy) applets[applet_count++] = copy;
        }
    }
    closedir(dir);

    ensure_dir(target_dir, 0755);
    if (mount("tmpfs", target_dir, "tmpfs", MS_NOSUID | MS_NODEV, "size=64m,mode=0755") == 0) {
        char dst_bin[512];
        snprintf(dst_bin, sizeof(dst_bin), "%s/dl-bash", target_dir);
        int ok = (copy_single_file("/dl-bin/dl-bash", dst_bin, 0755, 1) == 0);
        if (ok) {
            char link_path[512];
            for (size_t i = 0; i < applet_count; i++) {
                int n = snprintf(link_path, sizeof(link_path), "%s/%s", target_dir, applets[i]);
                if (n > 0 && (size_t)n < sizeof(link_path)) {
                    (void)symlink("/dl-bin/dl-bash", link_path);
                }
            }
            (void)mount(
                NULL,
                target_dir,
                NULL,
                MS_REMOUNT | MS_RDONLY | MS_NOSUID | MS_NODEV,
                NULL
            );
        } else {
            (void)umount2(target_dir, MNT_DETACH);
        }
    }
    for (size_t i = 0; i < applet_count; i++) free(applets[i]);
}

/* Bring up loopback, eth0 (192.168.86.100/24), and default gateway without forking. */
static void setup_network_no_fork(void) {
    int sock = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (sock < 0) return;

    struct ifreq ifr;
    memset(&ifr, 0, sizeof(ifr));
    strncpy(ifr.ifr_name, "lo", IFNAMSIZ - 1);
    if (ioctl(sock, SIOCGIFFLAGS, &ifr) == 0) {
        ifr.ifr_flags |= (IFF_UP | IFF_RUNNING);
        (void)ioctl(sock, SIOCSIFFLAGS, &ifr);
    }

    memset(&ifr, 0, sizeof(ifr));
    strncpy(ifr.ifr_name, "eth0", IFNAMSIZ - 1);
    struct sockaddr_in *addr = (struct sockaddr_in *)&ifr.ifr_addr;
    addr->sin_family = AF_INET;
    addr->sin_addr.s_addr = htonl((192u << 24) | (168u << 16) | (86u << 8) | 100u);
    (void)ioctl(sock, SIOCSIFADDR, &ifr);

    memset(&ifr, 0, sizeof(ifr));
    strncpy(ifr.ifr_name, "eth0", IFNAMSIZ - 1);
    addr = (struct sockaddr_in *)&ifr.ifr_netmask;
    addr->sin_family = AF_INET;
    addr->sin_addr.s_addr = htonl(0xFFFFFF00u);
    (void)ioctl(sock, SIOCSIFNETMASK, &ifr);

    memset(&ifr, 0, sizeof(ifr));
    strncpy(ifr.ifr_name, "eth0", IFNAMSIZ - 1);
    if (ioctl(sock, SIOCGIFFLAGS, &ifr) == 0) {
        ifr.ifr_flags |= (IFF_UP | IFF_RUNNING);
        (void)ioctl(sock, SIOCSIFFLAGS, &ifr);
    }

    struct rtentry rt;
    memset(&rt, 0, sizeof(rt));
    ((struct sockaddr_in *)&rt.rt_dst)->sin_family = AF_INET;
    ((struct sockaddr_in *)&rt.rt_genmask)->sin_family = AF_INET;
    ((struct sockaddr_in *)&rt.rt_gateway)->sin_family = AF_INET;
    ((struct sockaddr_in *)&rt.rt_gateway)->sin_addr.s_addr =
        htonl((192u << 24) | (168u << 16) | (86u << 8) | 1u);
    rt.rt_flags = RTF_UP | RTF_GATEWAY;
    rt.rt_dev = "eth0";
    (void)ioctl(sock, SIOCADDRT, &rt);

    close(sock);
}

/* Format (if uninitialized) and activate the ephemeral 2 GiB SSD swap device (no zram). */
static void setup_ssd_swap(const char *dev_path) {
    int fd = open(dev_path, O_RDWR | O_CLOEXEC);
    if (fd < 0) return;

    uint64_t dev_bytes = 0;
    if (ioctl(fd, BLKGETSIZE64, &dev_bytes) != 0 || dev_bytes < 65536u) {
        close(fd);
        return;
    }

    uint8_t page[4096];
    memset(page, 0, sizeof(page));
    ssize_t r = pread(fd, page, 10, 4086);
    if (r != 10 || memcmp(page, "SWAPSPACE2", 10) != 0) {
        memset(page, 0, sizeof(page));
        uint32_t version = 1u;
        uint32_t last_page = (uint32_t)((dev_bytes / 4096u) - 1u);
        uint32_t nr_badpages = 0u;
        write_u32_le(page + 1024, version);
        write_u32_le(page + 1028, last_page);
        write_u32_le(page + 1032, nr_badpages);
        /* Deterministic synthetic UUID marker for ephemeral swap */
        static const uint8_t swap_uuid[16] = {
            0x44, 0x4C, 0x53, 0x57, 0x41, 0x50, 0x30, 0x31,
            0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01
        };
        memcpy(page + 1036, swap_uuid, 16);
        memcpy(page + 1052, "dl-swap", 7);
        memcpy(page + 4086, "SWAPSPACE2", 10);
        ssize_t w = pwrite(fd, page, sizeof(page), 0);
        (void)w;
        (void)fsync(fd);
    }
    close(fd);

    if (syscall(SYS_swapon, dev_path, SWAP_FLAG_DISCARD) != 0) {
        (void)syscall(SYS_swapon, dev_path, 0);
    }
}

static void emit_boot_stage(const char *serial_dev, uint8_t sub_pct, uint8_t unpacking) {
    int fd = open(serial_dev, O_WRONLY | O_NOCTTY | O_CLOEXEC);
    if (fd < 0) return;
    struct termios tio;
    if (tcgetattr(fd, &tio) == 0) {
        cfmakeraw(&tio);
        cfsetispeed(&tio, B115200);
        cfsetospeed(&tio, B115200);
        tio.c_cflag |= (CLOCAL | CREAD | CS8);
        (void)tcsetattr(fd, TCSANOW, &tio);
    }
    uint8_t frame[13];
    frame[0] = MAGIC_0;
    frame[1] = MAGIC_1;
    frame[2] = TAG_BOOT_STAGE;
    frame[3] = 0;
    frame[4] = 0;
    frame[5] = 0;
    frame[6] = 0;
    frame[7] = 2;
    frame[8] = 0;
    frame[9] = 0;
    frame[10] = 0;
    frame[11] = sub_pct;
    frame[12] = unpacking;
    size_t off = 0;
    while (off < sizeof(frame)) {
        ssize_t n = write(fd, frame + off, sizeof(frame) - off);
        if (n <= 0) break;
        off += (size_t)n;
    }
    close(fd);
}

static void maybe_pivot_to_ssd_rootfs(const char *serial_dev) {
    struct stat st;
    if (stat("/dev/vda", &st) != 0) {
        /* Graceful fallback if virtio-blk root disk is unavailable. */
        ensure_dir("/mnt/host9p", 0755);
        if (mount("host9p", "/mnt/host9p", "9p", 0,
                  "trans=virtio,version=9p2000.L,cache=none,msize=65536,access=any") == 0
            || errno == EBUSY) {
            ensure_dir("/mnt/host9p/dl-port", 0755);
            ensure_dir("/dl-port", 0755);
            (void)mount("/mnt/host9p/dl-port", "/dl-port", NULL, MS_BIND, NULL);
        }
        stage_dl_bin_tmpfs_at("/dl-bin");
        ensure_dir("/root", 0700);
        ensure_dir("/workspaces", 0755);
        (void)unlink("/workspace");
        (void)symlink("/root", "/workspace");
        return;
    }

    ensure_dir("/mnt/ssd", 0755);
    if (mount("/dev/vda", "/mnt/ssd", "ext4", MS_NOATIME, "commit=15,data=ordered") != 0) {
        emit_boot_stage(serial_dev, BOOT_STAGE_EXT4_MOUNT_FAILED, 0);
        return;
    }
    emit_boot_stage(serial_dev, 35, 0);

    if (stat("/mnt/ssd/bin/busybox", &st) != 0) {
        /* First boot on newly seeded 32 GiB ext4: populate Alpine base userspace. */
        static const char *const base_entries[] = {
            "bin", "etc", "lib", "lib64", "sbin", "usr", "var", "opt", "home"
        };
        const size_t n_entries = sizeof(base_entries) / sizeof(base_entries[0]);
        for (size_t i = 0; i < n_entries; i++) {
            emit_boot_stage(serial_dev, (uint8_t)(40u + (i * 40u) / n_entries), 1);
            char src[64], dst[128];
            snprintf(src, sizeof(src), "/%s", base_entries[i]);
            snprintf(dst, sizeof(dst), "/mnt/ssd/%s", base_entries[i]);
            if (lstat(src, &st) == 0) {
                copy_tree_recursive(src, dst, 0);
            }
        }
        emit_boot_stage(serial_dev, 80, 1);
    }

    ensure_dir("/mnt/ssd/sbin", 0755);
    (void)copy_single_file("/sbin/dl-guestd", "/mnt/ssd/sbin/dl-guestd", 0755, 1);
    ensure_dir("/mnt/ssd/etc", 0755);
    write_small_file("/mnt/ssd/etc/resolv.conf", "nameserver 192.168.86.1\n", 0644);
    write_small_file("/mnt/ssd/etc/hosts", "127.0.0.1 localhost\n::1 localhost\n", 0644);
    write_small_file("/mnt/ssd/etc/hostname", "daat-locus\n", 0644);

    ensure_dir("/mnt/ssd/proc", 0555);
    ensure_dir("/mnt/ssd/sys", 0555);
    ensure_dir("/mnt/ssd/dev", 0755);
    ensure_dir("/mnt/ssd/tmp", 01777);
    ensure_dir("/mnt/ssd/run", 0755);
    ensure_dir("/mnt/ssd/mnt", 0755);
    ensure_dir("/mnt/ssd/mnt/host9p", 0755);
    ensure_dir("/mnt/ssd/root", 0700);
    ensure_dir("/mnt/ssd/workspaces", 0755);
    ensure_dir("/mnt/ssd/dl-bin", 0755);
    ensure_dir("/mnt/ssd/dl-port", 0755);

    if (mount("host9p", "/mnt/ssd/mnt/host9p", "9p", 0,
              "trans=virtio,version=9p2000.L,cache=none,msize=65536,access=any") == 0
        || errno == EBUSY) {
        ensure_dir("/mnt/ssd/mnt/host9p/dl-port", 0755);
        (void)mount("/mnt/ssd/mnt/host9p/dl-port", "/mnt/ssd/dl-port", NULL, MS_BIND, NULL);

        /* One-time legacy OPFS migration from pre-SSD releases. */
        if (stat("/mnt/ssd/.dl-migrated-v1", &st) != 0
            && stat("/mnt/ssd/mnt/host9p/legacy-migrate", &st) == 0) {
            if (stat("/mnt/ssd/mnt/host9p/legacy-migrate/root", &st) == 0) {
                copy_tree_recursive("/mnt/ssd/mnt/host9p/legacy-migrate/root", "/mnt/ssd/root", 0);
            }
            if (stat("/mnt/ssd/mnt/host9p/legacy-migrate/workspaces", &st) == 0) {
                copy_tree_recursive(
                    "/mnt/ssd/mnt/host9p/legacy-migrate/workspaces",
                    "/mnt/ssd/workspaces",
                    0
                );
            }
            write_small_file("/mnt/ssd/.dl-migrated-v1", "1\n", 0644);
        }
    }

    emit_boot_stage(serial_dev, 85, 0);
    /* Always keep /dl-bin/dl-bash + 96 symlinks in fast RAM tmpfs matching this web build. */
    stage_dl_bin_tmpfs_at("/mnt/ssd/dl-bin");

    if (lstat("/mnt/ssd/workspace", &st) != 0) {
        (void)symlink("/root", "/mnt/ssd/workspace");
    }

    /* Move virtual filesystems under /mnt/ssd and pivot root cleanly. */
    (void)mount("/proc", "/mnt/ssd/proc", NULL, MS_MOVE, NULL);
    (void)mount("/sys", "/mnt/ssd/sys", NULL, MS_MOVE, NULL);
    (void)mount("/dev", "/mnt/ssd/dev", NULL, MS_MOVE, NULL);
    (void)mount("/tmp", "/mnt/ssd/tmp", NULL, MS_MOVE, NULL);

    if (chdir("/mnt/ssd") == 0
        && mount(".", "/", NULL, MS_MOVE, NULL) == 0
        && chroot(".") == 0
        && chdir("/") == 0) {
        emit_boot_stage(serial_dev, 95, 0);
        char *const args[] = {
            "/sbin/dl-guestd",
            "--post-switch",
            "--serial",
            (char *)serial_dev,
            NULL,
        };
        execv("/sbin/dl-guestd", args);
    }
}

static void bootstrap_guest_init(const char *serial_dev) {
    umask(0022);
    ensure_dir("/proc", 0555);
    ensure_dir("/sys", 0555);
    ensure_dir("/dev", 0755);
    (void)mount("proc", "/proc", "proc", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL);
    (void)mount("sysfs", "/sys", "sysfs", MS_NOSUID | MS_NOEXEC | MS_NODEV, NULL);
    (void)mount("devtmpfs", "/dev", "devtmpfs", MS_NOSUID, "mode=0755");
    emit_boot_stage(serial_dev, 15, 0);
    ensure_dir("/dev/pts", 0755);
    ensure_dir("/dev/shm", 01777);
    ensure_dir("/tmp", 01777);
    (void)mount("devpts", "/dev/pts", "devpts", MS_NOSUID | MS_NOEXEC, "gid=5,mode=620,ptmxmode=666");
    (void)mount("tmpfs", "/dev/shm", "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777");
    (void)mount("tmpfs", "/tmp", "tmpfs", MS_NOSUID | MS_NODEV, "mode=1777");

    write_small_file("/proc/sys/vm/overcommit_memory", "1\n", 0644);
    write_small_file("/proc/sys/vm/swappiness", "30\n", 0644);
    (void)sethostname("daat-locus", 10);

    setup_network_no_fork();
    setup_ssd_swap("/dev/vdb");
    maybe_pivot_to_ssd_rootfs(serial_dev);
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
    int post_switch = 0;
    int force_init = (getpid() == 1);
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--post-switch") == 0) {
            post_switch = 1;
        } else if (strcmp(argv[i], "--init") == 0) {
            force_init = 1;
        } else if (strcmp(argv[i], "--serial") == 0 && i + 1 < argc) {
            serial_dev = argv[++i];
        }
    }

    if (force_init && !post_switch) {
        bootstrap_guest_init(serial_dev);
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

    send_ready(0);

    for (;;) {
        struct pollfd pfds[2 + MAX_SLOTS * 3];
        int slot_map[2 + MAX_SLOTS * 3];
        int role_map[2 + MAX_SLOTS * 3];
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
                if (rev & POLLOUT) pump_slot_stdin(s);
                if (rev & (POLLIN | POLLHUP | POLLERR)) drain_output_fd(s, 0);
            } else if (role_map[k] == 2) {
                if (rev & (POLLIN | POLLHUP | POLLERR)) drain_output_fd(s, 1);
            } else if (role_map[k] == 3) {
                if (rev & (POLLOUT | POLLHUP | POLLERR)) pump_slot_stdin(s);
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

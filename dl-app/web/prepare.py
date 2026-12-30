"""Prepare x86 Linux guest binaries, Alpine rootfs, warm v86 snapshot, and WASM site for DaatLocus Web.

Symmetric counterpart to `dl-app/android/prepare.py`:
1. Cross-compiles `dl-guestd.c` to static `i686-linux-musl` ELF32 (`EM_386 == 3`) via `zig cc`.
2. Cross-compiles `daat-locus-bash` (`--bin dl-bash`) to static `i686-unknown-linux-musl` ELF32
   via `zig cc` + `cargo rustc`, providing all 96 verified `DL.CommandRuntime` applets and
   `tool_port` RPC client support.
3. Fetches and SHA-256-verifies pinned `copy/v86` (BSD-2-Clause), `fzstd` (MIT), Alpine Linux
   v3.24 `x86` minirootfs, and `linux-virt` kernel + `virtio-9p` modules, preserving third-party
   license texts under `third-party/`.
4. Emits a content-addressed `v86` flat `9p` filesystem (`rootfs.json` + `rootfs-flat/`) with
   `/sbin/dl-guestd`, `/dl-bin/dl-bash` + 96 applet symlinks, and `/workspace`, `/root`, `/dl-port`,
   plus a minimal `<1 MB` `initrd.img` that loads `netfs`/`9pnet`/`9pnet_virtio`/`9p` and switches
   root onto `host9p`.
5. Boots `v86` headlessly in Node.js until `dl-guestd` emits its `[0xD1, 0x4C, 0x80]` `TAG_READY`
   frame on `/dev/ttyS0`, saves the warm VM memory image, and compresses it to `vmstate.bin.zst`.
6. With `--build-wasm`, compiles `dl-app` for `wasm32-unknown-unknown`, runs `wasm-bindgen`
   (and optional `wasm-opt`), writes `.nojekyll`, and verifies GitHub Pages size quotas.
"""

import argparse
import gzip
from hashlib import sha256
import io
import json
import os
from pathlib import Path, PurePosixPath
import re
import shlex
import shutil
import stat
import struct
import subprocess
import tarfile
import urllib.error
import urllib.request

HERE = Path(__file__).resolve().parent
WORKSPACE = HERE.parents[1]
OUT = WORKSPACE / "target/web-runtime"
SITE = OUT / "site"
LINUX_DIR = SITE / "linux"
FLAT_DIR = LINUX_DIR / "rootfs-flat"
THIRD_PARTY = SITE / "third-party"
GEN_WEB = WORKSPACE / "dl-app/gen/web"

ALPINE_BASE = "https://dl-cdn.alpinelinux.org/alpine/v3.24"
ALPINE_VERSION = "3.24.4"
ALPINE_MINIROOTFS_REL = f"releases/x86/alpine-minirootfs-{ALPINE_VERSION}-x86.tar.gz"
ALPINE_MINIROOTFS_SHA256 = "df793865bf166c10acaad3a4d5d40498f9ee3f89fa405d39c7f540464fb3b0c1"
ALPINE_LINUX_VIRT_APK = "linux-virt-6.18.71-r0.apk"
ALPINE_LINUX_VIRT_SHA256 = "1ab0feea21ab69993022b088164bde4c5b2c716ee3c1549ebc3d89f9daacab2b"

V86_NPM_VERSION = "0.5.553%2Bgd7a5364"
V86_CDN_BASE = f"https://cdn.jsdelivr.net/npm/v86@{V86_NPM_VERSION}/build"
V86_COMMIT = "d7a5364d4c760cd9f758a3b5fe6654180f3c1e80"
V86_RAW_BASE = f"https://raw.githubusercontent.com/copy/v86/{V86_COMMIT}"
V86_ASSETS = (
    (f"{V86_CDN_BASE}/libv86.js", "libv86.js", "34e7f02ea9af93a08fc477b2841990f2188cd365ed79c521ea9b241df4b64b18", LINUX_DIR / "libv86.js"),
    (f"{V86_CDN_BASE}/v86.wasm", "v86.wasm", "879a5039fde2798fc8c0709d77579e1fc73344ed42a95586098c99d2fd99a6dd", LINUX_DIR / "v86.wasm"),
    (f"{V86_RAW_BASE}/bios/seabios.bin", "seabios.bin", "abbce549d75a0cfe9c2b920002c03a08ffa4de3a9cb76b8cd7704d29700b489b", LINUX_DIR / "seabios.bin"),
    (f"{V86_RAW_BASE}/bios/vgabios.bin", "vgabios.bin", "0294200cc57bea6bcf6e5592394952561598205d726b70173c2d55c503fdaa30", LINUX_DIR / "vgabios.bin"),
    (f"{V86_RAW_BASE}/LICENSE", "LICENSE", "3f61ba65e3215b09ef264ba8d777d73c19644309fbb705967634eb5147e500a0", THIRD_PARTY / "v86-LICENSE.txt"),
)

FZSTD_VERSION = "0.1.1"
FZSTD_URL = f"https://cdn.jsdelivr.net/npm/fzstd@{FZSTD_VERSION}/umd/index.js"
FZSTD_SHA256 = "fbea1c25c4413b620ca3f59e6037d9f6c675c5c7f690e4d660143188f686461d"
FZSTD_LICENSE_URL = f"https://cdn.jsdelivr.net/npm/fzstd@{FZSTD_VERSION}/LICENSE"
FZSTD_LICENSE_SHA256 = "62249119bb7df6e54300f37a37145c26a6d4420410aac8881a119c5b427cf751"

INITRD_MODULES = (
    ("kernel/fs/netfs/netfs.ko", "modules/netfs.ko"),
    ("kernel/net/9p/9pnet.ko", "modules/9pnet.ko"),
    ("kernel/net/9p/9pnet_virtio.ko", "modules/9pnet_virtio.ko"),
    ("kernel/fs/9p/9p.ko", "modules/9p.ko"),
)

PAGES_MAX_FILE_BYTES = 95 * 1024 * 1024
PAGES_MAX_SITE_BYTES = 950 * 1024 * 1024

# Exact 96-applet catalog from `crates/daat-locus-bash/src/host.rs` (`DL.CommandRuntime`).
DL_COMMAND_CATALOG = (
    "dl-bash", "bash", "sh", "rg", "grep", "find", "xargs",
    "arch", "b2sum", "base32", "base64", "basename", "basenc", "cat", "cksum",
    "comm", "cp", "csplit", "cut", "date", "dd", "df", "dir", "dircolors",
    "dirname", "du", "echo", "env", "expand", "expr", "factor", "false", "fmt",
    "fold", "head", "hostid", "hostname", "join", "kill", "link", "ln", "ls",
    "md5sum", "mkdir", "mktemp", "more", "mv", "nice", "nl", "nohup", "nproc",
    "numfmt", "od", "paste", "pathchk", "pr", "printenv", "printf", "ptx", "pwd",
    "readlink", "realpath", "rm", "rmdir", "seq", "sha1sum", "sha224sum", "sha256sum",
    "sha384sum", "sha512sum", "shred", "shuf", "sleep", "sort", "split", "sum", "sync",
    "tac", "tail", "tee", "test", "timeout", "touch", "tr", "true", "truncate", "tsort",
    "tty", "uname", "unexpand", "uniq", "unlink", "uptime", "vdir", "wc",
    "whoami", "yes", "[",
)

# `v86` `fs2json` entry field indices & short SHA-256 prefix length
IDX_NAME = 0
IDX_SIZE = 1
IDX_MTIME = 2
IDX_MODE = 3
IDX_UID = 4
IDX_GID = 5
IDX_TARGET = 6
HASH_LENGTH = 10


def fetch_url(url: str, dest: Path, expected_sha256: str | None = None) -> Path:
    if dest.is_file():
        if expected_sha256 is None or sha256(dest.read_bytes()).hexdigest() == expected_sha256:
            return dest
    dest.parent.mkdir(parents=True, exist_ok=True)
    req = urllib.request.Request(url, headers={"User-Agent": "DaatLocus-WebPrepare/1.0"})
    with urllib.request.urlopen(req, timeout=120) as resp:
        data = resp.read()
    if expected_sha256 is not None:
        actual = sha256(data).hexdigest()
        if actual != expected_sha256:
            raise RuntimeError(f"Checksum mismatch for {url}: expected {expected_sha256}, got {actual}")
    dest.write_bytes(data)
    return dest


def fetch_alpine_linux_virt(cache_dir: Path) -> Path:
    pinned_dest = cache_dir / ALPINE_LINUX_VIRT_APK
    pinned_url = f"{ALPINE_BASE}/main/x86/{ALPINE_LINUX_VIRT_APK}"
    try:
        return fetch_url(pinned_url, pinned_dest, ALPINE_LINUX_VIRT_SHA256)
    except urllib.error.HTTPError as err:
        if err.code != 404:
            raise

    # Alpine rotates `main/x86/` to newer patch builds; fall back to `APKINDEX.tar.gz`.
    index_path = fetch_url(f"{ALPINE_BASE}/main/x86/APKINDEX.tar.gz", cache_dir / "APKINDEX.tar.gz")
    with tarfile.open(index_path, mode="r:gz") as tf:
        index_bytes = tf.extractfile("APKINDEX").read()

    version = None
    for stanza in index_bytes.decode("utf-8", "replace").split("\n\n"):
        fields = {}
        for line in stanza.splitlines():
            if len(line) >= 2 and line[1] == ":":
                fields[line[0]] = line[2:]
        if fields.get("P") == "linux-virt" and "V" in fields:
            version = fields["V"]
            break
    if not version:
        raise RuntimeError("Could not locate P:linux-virt in Alpine main/x86 APKINDEX")

    apk_name = f"linux-virt-{version}.apk"
    dest = fetch_url(f"{ALPINE_BASE}/main/x86/{apk_name}", cache_dir / apk_name)
    with tarfile.open(dest, mode="r:gz", ignore_zeros=True) as tf:
        if "boot/vmlinuz-virt" not in tf.getnames():
            raise RuntimeError(f"{apk_name} does not contain boot/vmlinuz-virt")
    return dest


def verify_i386_static_elf(path: Path) -> None:
    """Verify a static 32-bit little-endian x86 (`EM_386 == 3`) Linux ELF binary."""
    data = path.read_bytes()
    if len(data) < 52 or data[:6] != b"\x7fELF\x01\x01":
        raise RuntimeError(f"Expected 32-bit little-endian ELF: {path}")
    e_machine = struct.unpack_from("<H", data, 18)[0]
    if e_machine != 3:
        raise RuntimeError(f"Expected EM_386 (3) ELF machine, got {e_machine}: {path}")
    phoff = struct.unpack_from("<I", data, 28)[0]
    phentsize, phnum = struct.unpack_from("<HH", data, 42)
    for i in range(phnum):
        p_type = struct.unpack_from("<I", data, phoff + phentsize * i)[0]
        if p_type == 3:  # PT_INTERP
            raise RuntimeError(f"Expected static musl ELF without PT_INTERP dynamic loader: {path}")


def build_guestd(zig: str) -> Path:
    dest = OUT / "dl-guestd"
    cmd = [
        zig, "cc", "-target", "x86-linux-musl",
        "-std=c11", "-O2", "-static",
        "-Wall", "-Wextra", "-Werror",
        "-Wl,--build-id=none,--strip-all",
        str(HERE / "dl-guestd.c"),
        "-o", str(dest),
    ]
    subprocess.run(cmd, cwd=WORKSPACE, check=True)
    verify_i386_static_elf(dest)
    return dest


def build_dl_bash(zig: str) -> Path:
    installed = subprocess.run(
        ["rustup", "target", "list", "--installed"],
        cwd=WORKSPACE,
        capture_output=True,
        text=True,
        check=False,
    )
    if installed.returncode == 0 and "i686-unknown-linux-musl" not in installed.stdout.splitlines():
        raise SystemExit(
            "Missing Rust target `i686-unknown-linux-musl`. "
            "Install it with: rustup target add i686-unknown-linux-musl"
        )

    env = os.environ.copy()
    for tool, args in [("cc", "cc -target x86-linux-musl"), ("ar", "ar")]:
        if os.name == "nt":
            wrapper = OUT / f"guest-x86-{tool}.cmd"
            if tool == "cc":
                wrapper.write_text(
                    "@echo off\n"
                    "echo %* | findstr /C:\"-mavx512\" >nul && exit /b 1\n"
                    f'"{zig}" {args} %*\n',
                    encoding="utf-8",
                )
            else:
                wrapper.write_text(f'@"{zig}" {args} %*\n', encoding="utf-8")
        else:
            wrapper = OUT / f"guest-x86-{tool}"
            if tool == "cc":
                # Zig 0.15.2 (Clang 20) accepts -mavx512f/-mavx512vl without evex512 in flag
                # probes, breaking blake3_avx512.c on i686. v86 has no AVX-512 anyway, so
                # decline those flags and let blake3 cleanly select its NoAVX512 path.
                wrapper.write_text(
                    "#!/bin/sh\n"
                    'for arg in "$@"; do\n'
                    '  case "$arg" in\n'
                    "    -mavx512f|-mavx512vl) exit 1 ;;\n"
                    "  esac\n"
                    "done\n"
                    f'exec {shlex.quote(zig)} {args} "$@"\n',
                    encoding="utf-8",
                )
            else:
                wrapper.write_text(f'#!/bin/sh\nexec {shlex.quote(zig)} {args} "$@"\n', encoding="utf-8")
            wrapper.chmod(0o755)
        env[f"{tool.upper()}_i686_unknown_linux_musl"] = str(wrapper)

    env["CRATE_CC_NO_DEFAULTS"] = "1"
    env["CFLAGS_i686_unknown_linux_musl"] = "-O2 -fno-sanitize=all"

    subprocess.run(
        [
            "cargo", "rustc", "--locked",
            "-p", "daat-locus-bash",
            "--bin", "dl-bash",
            "--release",
            "--target", "i686-unknown-linux-musl",
            "--target-dir", str(OUT / "guest"),
            "--",
            "-C", "target-feature=+crt-static",
            "-C", "linker=rust-lld",
            "-C", "linker-flavor=ld.lld",
        ],
        cwd=WORKSPACE,
        env=env,
        check=True,
    )
    image = OUT / "guest/i686-unknown-linux-musl/release/dl-bash"
    verify_i386_static_elf(image)
    LINUX_DIR.mkdir(parents=True, exist_ok=True)
    staged = LINUX_DIR / "dl-bash"
    shutil.copyfile(image, staged)
    return staged


def stage_web_shell_files() -> None:
    SITE.mkdir(parents=True, exist_ok=True)
    # Disable Jekyll on GitHub Pages so underscore-prefixed files are served verbatim.
    (SITE / ".nojekyll").write_bytes(b"")
    for filename in ("index.html", "opfs-sync-worker.js", "dl-vm-worker.js"):
        shutil.copyfile(HERE / filename, SITE / filename)


def fetch_v86_and_decoders() -> None:
    LINUX_DIR.mkdir(parents=True, exist_ok=True)
    THIRD_PARTY.mkdir(parents=True, exist_ok=True)

    local_v86 = os.environ.get("V86_DIR")
    if local_v86:
        src = Path(local_v86).resolve()
        shutil.copyfile(src / "build/libv86.js", LINUX_DIR / "libv86.js")
        shutil.copyfile(src / "build/v86.wasm", LINUX_DIR / "v86.wasm")
        shutil.copyfile(src / "bios/seabios.bin", LINUX_DIR / "seabios.bin")
        shutil.copyfile(src / "bios/vgabios.bin", LINUX_DIR / "vgabios.bin")
        shutil.copyfile(src / "LICENSE", THIRD_PARTY / "v86-LICENSE.txt")
    else:
        cache = OUT / "cache/v86"
        for url, cache_name, digest, target in V86_ASSETS:
            shutil.copyfile(fetch_url(url, cache / cache_name, digest), target)

    cache_fzstd = OUT / "cache/fzstd"
    shutil.copyfile(fetch_url(FZSTD_URL, cache_fzstd / "fzstd.js", FZSTD_SHA256), LINUX_DIR / "fzstd.js")
    shutil.copyfile(
        fetch_url(FZSTD_LICENSE_URL, cache_fzstd / "LICENSE", FZSTD_LICENSE_SHA256),
        THIRD_PARTY / "fzstd-LICENSE.txt",
    )


class Flat9pBuilder:
    """Builds `v86`'s content-addressed `fs2json` manifest and `rootfs-flat/` chunks."""

    def __init__(self, flat_dir: Path) -> None:
        self.flat_dir = flat_dir
        self.flat_dir.mkdir(parents=True, exist_ok=True)
        self.zstd_bin = shutil.which("zstd")
        self.total_size = 0
        self.tree: dict[str, dict] = {
            "": {"type": "dir", "mode": stat.S_IFDIR | 0o755, "children": {}}
        }

    def ensure_dir(self, posix_path: str, mode: int = 0o755) -> dict:
        clean = posix_path.strip("/")
        if not clean:
            return self.tree[""]
        cur = self.tree[""]
        for part in clean.split("/"):
            children = cur["children"]
            if part not in children or children[part]["type"] != "dir":
                children[part] = {
                    "type": "dir",
                    "mode": stat.S_IFDIR | (mode & 0o7777),
                    "children": {},
                }
            cur = children[part]
        return cur

    def add_file(self, posix_path: str, payload: bytes, mode: int = 0o644) -> None:
        clean = posix_path.strip("/")
        parts = clean.split("/")
        leaf = parts.pop()
        parent = self.ensure_dir("/".join(parts))
        digest = sha256(payload).hexdigest()[:HASH_LENGTH]
        if self.zstd_bin and len(payload) >= 4096:
            chunk_name = f"{digest}.bin.zst"
            chunk_path = self.flat_dir / chunk_name
            if not chunk_path.is_file():
                raw_tmp = self.flat_dir / f"{digest}.tmp"
                try:
                    raw_tmp.write_bytes(payload)
                    subprocess.run(
                        [
                            self.zstd_bin,
                            "-9",
                            "-T0",
                            "-q",
                            "-f",
                            str(raw_tmp),
                            "-o",
                            str(chunk_path),
                        ],
                        cwd=WORKSPACE,
                        check=True,
                    )
                finally:
                    if raw_tmp.exists():
                        raw_tmp.unlink()
        else:
            chunk_name = f"{digest}.bin"
            chunk_path = self.flat_dir / chunk_name
            if not chunk_path.is_file():
                chunk_path.write_bytes(payload)
        self.total_size += len(payload)
        parent["children"][leaf] = {
            "type": "file",
            "size": len(payload),
            "mode": stat.S_IFREG | (mode & 0o7777),
            "sha": chunk_name,
        }

    def add_symlink(self, posix_path: str, target: str) -> None:
        clean = posix_path.strip("/")
        parts = clean.split("/")
        leaf = parts.pop()
        parent = self.ensure_dir("/".join(parts))
        parent["children"][leaf] = {
            "type": "symlink",
            "size": len(target.encode("utf-8")),
            "mode": stat.S_IFLNK | 0o777,
            "target": target,
        }

    def _serialize_node(self, name: str, node: dict) -> list:
        if node["type"] == "dir":
            children = [
                self._serialize_node(child_name, child)
                for child_name, child in sorted(node["children"].items())
            ]
            return [name, 0, 0, node["mode"], 0, 0, children]
        if node["type"] == "symlink":
            return [name, node["size"], 0, node["mode"], 0, 0, node["target"]]
        return [name, node["size"], 0, node["mode"], 0, 0, node["sha"]]

    def write_manifest(self, manifest_path: Path) -> None:
        root_children = [
            self._serialize_node(name, child)
            for name, child in sorted(self.tree[""]["children"].items())
        ]
        manifest = {
            "fsroot": root_children,
            "version": 3,
            "size": self.total_size,
        }
        manifest_path.write_text(json.dumps(manifest, separators=(",", ":")), encoding="utf-8")


class CpioNewcBuilder:
    """Deterministic SVR4 `newc` (`070701`) cpio builder for the tiny `virtio-9p` initramfs."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._next_ino = 1

    def _append_entry(self, name: str, mode: int, data: bytes, nlink: int = 1) -> None:
        name_bytes = name.encode("utf-8") + b"\x00"
        ino = self._next_ino
        self._next_ino += 1
        header = (
            f"070701{ino:08x}{mode:08x}{0:08x}{0:08x}{nlink:08x}{0:08x}"
            f"{len(data):08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(name_bytes):08x}{0:08x}"
        ).encode("ascii")
        self._buf.extend(header)
        self._buf.extend(name_bytes)
        name_pad = (-len(self._buf)) % 4
        if name_pad:
            self._buf.extend(b"\x00" * name_pad)
        self._buf.extend(data)
        data_pad = (-len(self._buf)) % 4
        if data_pad:
            self._buf.extend(b"\x00" * data_pad)

    def add_dir(self, path: str, mode: int = 0o755) -> None:
        self._append_entry(path.strip("/"), stat.S_IFDIR | (mode & 0o7777), b"", nlink=2)

    def add_file(self, path: str, data: bytes, mode: int = 0o644) -> None:
        self._append_entry(path.strip("/"), stat.S_IFREG | (mode & 0o7777), data, nlink=1)

    def add_symlink(self, path: str, target: str) -> None:
        self._append_entry(path.strip("/"), stat.S_IFLNK | 0o777, target.encode("utf-8"), nlink=1)

    def write_gzip(self, dest: Path) -> None:
        self._append_entry("TRAILER!!!", 0, b"", nlink=1)
        dest.parent.mkdir(parents=True, exist_ok=True)
        with dest.open("wb") as raw_f, gzip.GzipFile(filename="", mode="wb", fileobj=raw_f, mtime=0) as gz_f:
            gz_f.write(self._buf)


def build_initrd(dest: Path, busybox_bytes: bytes, musl_bytes: bytes, modules: dict[str, bytes]) -> None:
    cpio = CpioNewcBuilder()
    for d in ("bin", "sbin", "lib", "dev", "proc", "sys", "modules", "newroot"):
        cpio.add_dir(d, 0o755)
    cpio.add_file("bin/busybox", busybox_bytes, 0o755)
    cpio.add_file("lib/ld-musl-i386.so.1", musl_bytes, 0o755)
    cpio.add_symlink("lib/libc.musl-x86.so.1", "ld-musl-i386.so.1")
    for link_path in ("bin/sh", "bin/mount", "bin/umount", "sbin/insmod", "sbin/switch_root"):
        cpio.add_symlink(link_path, "/bin/busybox")
    for _, dest_path in INITRD_MODULES:
        cpio.add_file(dest_path, modules[dest_path], 0o644)
    init_script = (
        "#!/bin/sh\n"
        "/bin/mount -t proc proc /proc\n"
        "/bin/mount -t sysfs sysfs /sys\n"
        "/bin/mount -t devtmpfs devtmpfs /dev 2>/dev/null || true\n"
        "/sbin/insmod /modules/netfs.ko\n"
        "/sbin/insmod /modules/9pnet.ko\n"
        "/sbin/insmod /modules/9pnet_virtio.ko\n"
        "/sbin/insmod /modules/9p.ko\n"
        "/bin/mount -t 9p -o trans=virtio,version=9p2000.L,cache=none,msize=65536,rw host9p /newroot\n"
        "/bin/umount /dev /sys /proc 2>/dev/null || true\n"
        "exec /sbin/switch_root /newroot /sbin/dl-guestd\n"
    ).encode("utf-8")
    cpio.add_file("init", init_script, 0o755)
    cpio.write_gzip(dest)


def extract_kernel_and_modules(linux_virt_apk: Path) -> tuple[bytes, dict[str, bytes]]:
    bzimage = None
    modules: dict[str, bytes] = {}
    with tarfile.open(linux_virt_apk, mode="r:gz", ignore_zeros=True) as tf:
        for member in tf.getmembers():
            norm = member.name.lstrip("./")
            if norm == "boot/vmlinuz-virt":
                extracted = tf.extractfile(member)
                if extracted is None:
                    raise RuntimeError("Failed to read boot/vmlinuz-virt from linux-virt apk")
                bzimage = extracted.read()
                continue
            for suffix, dest_path in INITRD_MODULES:
                if norm.endswith("/" + suffix) or norm.endswith("/" + suffix + ".gz"):
                    extracted = tf.extractfile(member)
                    if extracted is None:
                        raise RuntimeError(f"Failed to read {member.name} from linux-virt apk")
                    raw = extracted.read()
                    if norm.endswith(".gz"):
                        raw = gzip.decompress(raw)
                    modules[dest_path] = raw
    if bzimage is None:
        raise RuntimeError(f"Missing boot/vmlinuz-virt in {linux_virt_apk}")
    missing = [dest_path for _, dest_path in INITRD_MODULES if dest_path not in modules]
    if missing:
        raise RuntimeError(f"Missing required 9p kernel modules in {linux_virt_apk}: {missing}")
    return bzimage, modules


def build_rootfs(guestd_bin: Path, dl_bash_bin: Path) -> None:
    cache = OUT / "cache/alpine"
    minirootfs = fetch_url(
        f"{ALPINE_BASE}/{ALPINE_MINIROOTFS_REL}",
        cache / PurePosixPath(ALPINE_MINIROOTFS_REL).name,
        ALPINE_MINIROOTFS_SHA256,
    )
    linux_virt_apk = fetch_alpine_linux_virt(cache)
    bzimage, modules = extract_kernel_and_modules(linux_virt_apk)
    (LINUX_DIR / "bzImage").write_bytes(bzimage)
    (THIRD_PARTY / "alpine-source.txt").write_text(
        f"Alpine Linux {ALPINE_VERSION} x86: {ALPINE_BASE}/releases/x86/\n"
        f"Kernel package: {ALPINE_BASE}/main/x86/{linux_virt_apk.name}\n",
        encoding="utf-8",
    )

    if FLAT_DIR.exists():
        shutil.rmtree(FLAT_DIR)
    builder = Flat9pBuilder(FLAT_DIR)
    extracted_files: dict[str, bytes] = {}
    busybox_bytes = None
    musl_bytes = None

    with tarfile.open(minirootfs, mode="r:gz") as archive:
        for member in archive:
            rel = PurePosixPath(member.name)
            if not rel.parts or (rel.parts[0] == "." and len(rel.parts) == 1):
                continue
            if rel.is_absolute() or ".." in rel.parts:
                continue
            clean = "/".join(p for p in rel.parts if p != ".")
            if not clean:
                continue
            if member.isdir():
                builder.ensure_dir(clean, member.mode & 0o777)
            elif member.issym():
                builder.add_symlink(clean, member.linkname)
            elif member.isfile() or member.islnk():
                if member.islnk():
                    target_clean = member.linkname.lstrip("./")
                    data = extracted_files.get(target_clean)
                    if data is None:
                        extracted = archive.extractfile(member)
                        data = extracted.read() if extracted is not None else b""
                else:
                    extracted = archive.extractfile(member)
                    data = extracted.read() if extracted is not None else b""
                extracted_files[clean] = data
                builder.add_file(clean, data, member.mode & 0o7777)
                if clean == "bin/busybox":
                    busybox_bytes = data
                elif clean == "lib/ld-musl-i386.so.1":
                    musl_bytes = data

    if busybox_bytes is None or musl_bytes is None:
        raise RuntimeError("Alpine minirootfs missing bin/busybox or lib/ld-musl-i386.so.1")

    build_initrd(LINUX_DIR / "initrd.img", busybox_bytes, musl_bytes, modules)

    for mount_dir, mode in (
        ("workspace", 0o755),
        ("root", 0o700),
        ("dl-bin", 0o755),
        ("dl-port", 0o755),
        ("dev", 0o755),
        ("proc", 0o555),
        ("sys", 0o555),
        ("tmp", 0o1777),
    ):
        builder.ensure_dir(mount_dir, mode)

    builder.add_file("sbin/dl-guestd", guestd_bin.read_bytes(), 0o755)
    builder.add_file("dl-bin/dl-bash", dl_bash_bin.read_bytes(), 0o755)
    for applet in DL_COMMAND_CATALOG:
        if applet != "dl-bash":
            builder.add_symlink(f"dl-bin/{applet}", "/dl-bin/dl-bash")

    builder.write_manifest(LINUX_DIR / "rootfs.json")


def build_warm_snapshot() -> None:
    node = shutil.which("node")
    if not node:
        raise SystemExit("Node.js (`node`) is required to capture the warm v86 VM snapshot")

    raw_state = OUT / "vmstate.bin"
    snap_script = OUT / "capture-snapshot.mjs"
    snap_script.write_text(
        """
import fs from "node:fs";
import path from "node:path";
import { createRequire } from "node:module";

const linuxDir = process.argv[2];
const outFile = process.argv[3];
const require = createRequire(import.meta.url);
const { V86 } = require(path.join(linuxDir, "libv86.js"));

const emulator = new V86({
    wasm_path: path.join(linuxDir, "v86.wasm"),
    memory_size: 512 * 1024 * 1024,
    vga_memory_size: 2 * 1024 * 1024,
    bios: { url: path.join(linuxDir, "seabios.bin") },
    vga_bios: { url: path.join(linuxDir, "vgabios.bin") },
    bzimage: { url: path.join(linuxDir, "bzImage") },
    initrd: { url: path.join(linuxDir, "initrd.img") },
    filesystem: {
        basefs: path.join(linuxDir, "rootfs.json"),
        baseurl: path.join(linuxDir, "rootfs-flat") + path.sep,
    },
    cmdline:
        "rw root=host9p rootfstype=9p rootflags=trans=virtio,version=9p2000.L,cache=none,msize=65536 " +
        "console=ttyS1 tsc=reliable mitigations=off random.trust_cpu=on init=/sbin/dl-guestd",
    autostart: true,
    uart1: true,
    uart2: true,
});

const rx = [];
const consoleLog = [];
let phase = "wait_ready";

function encodeWarmupSpawn() {
    const argv = ["/dl-bin/bash", "--dl-command-bundle", "true && /dl-bin/cat /dev/null"];
    const env = ["PATH=/dl-bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "HOME=/root", "TMPDIR=/tmp"];
    const cwd = Buffer.from("/tmp", "utf8");
    const parts = [];
    const head = Buffer.alloc(7);
    head[0] = 0; // non-tty
    head.writeUInt16LE(80, 1);
    head.writeUInt16LE(24, 3);
    head.writeUInt16LE(cwd.length, 5);
    parts.push(head, cwd);
    const argc = Buffer.alloc(2);
    argc.writeUInt16LE(argv.length, 0);
    parts.push(argc);
    for (const arg of argv) {
        const b = Buffer.from(arg, "utf8");
        const len = Buffer.alloc(4);
        len.writeUInt32LE(b.length, 0);
        parts.push(len, b);
    }
    const envc = Buffer.alloc(2);
    envc.writeUInt16LE(env.length, 0);
    parts.push(envc);
    for (const item of env) {
        const b = Buffer.from(item, "utf8");
        const len = Buffer.alloc(4);
        len.writeUInt32LE(b.length, 0);
        parts.push(len, b);
    }
    const payload = Buffer.concat(parts);
    const hdr = Buffer.alloc(11);
    hdr[0] = 0xd1;
    hdr[1] = 0x4c;
    hdr[2] = 0x01; // TAG_SPAWN
    hdr.writeUInt32LE(1, 3); // handle_id = 1
    hdr.writeUInt32LE(payload.length, 7);
    return Buffer.concat([hdr, payload]);
}

function sendSerial(buf) {
    if (typeof emulator.serial_send_bytes === "function") {
        emulator.serial_send_bytes(0, new Uint8Array(buf));
    } else {
        for (let i = 0; i < buf.length; i++) {
            emulator.bus.send("serial0-input", buf[i]);
        }
    }
}

emulator.add_listener("serial1-output-byte", (byte) => {
    consoleLog.push(byte & 0xff);
});

const timeout = setTimeout(() => {
    console.error(`Timed out in snapshot phase '${phase}' waiting on /dev/ttyS0`);
    if (consoleLog.length > 0) {
        console.error("--- kernel ttyS1 console ---");
        console.error(Buffer.from(consoleLog).toString("utf8"));
    }
    process.exit(1);
}, 120000);

let busy = false;
emulator.add_listener("serial0-output-byte", async (byte) => {
    if (phase === "done") return;
    rx.push(byte & 0xff);
    if (busy) return;
    busy = true;
    try {
        while (rx.length >= 11) {
            if (rx[0] !== 0xd1 || rx[1] !== 0x4c) {
                rx.shift();
                continue;
            }
            const tag = rx[2];
            const handleId = (rx[3] | (rx[4] << 8) | (rx[5] << 16) | (rx[6] << 24)) >>> 0;
            const len = (rx[7] | (rx[8] << 8) | (rx[9] << 16) | (rx[10] << 24)) >>> 0;
            if (rx.length < 11 + len) break;
            const payload = Buffer.from(rx.slice(11, 11 + len));
            rx.splice(0, 11 + len);

            if (phase === "wait_ready" && tag === 0x80) {
                phase = "wait_warmup_exit";
                sendSerial(encodeWarmupSpawn());
            } else if (phase === "wait_warmup_exit" && tag === 0x84 && handleId === 1) {
                const signaled = payload[0];
                const exitCode = payload.readInt32LE(1);
                if (signaled !== 0 || exitCode !== 0) {
                    console.error(`Warmup dl-bash exited abnormally: signaled=${signaled} code=${exitCode}`);
                    process.exit(1);
                }
                phase = "done";
                clearTimeout(timeout);
                const state = await emulator.save_state();
                fs.writeFileSync(outFile, Buffer.from(state));
                await emulator.destroy();
                process.exit(0);
            }
        }
    } finally {
        busy = false;
    }
});
""".lstrip(),
        encoding="utf-8",
    )

    subprocess.run([node, str(snap_script), str(LINUX_DIR), str(raw_state)], cwd=WORKSPACE, check=True)

    dest_zst = LINUX_DIR / "vmstate.bin.zst"
    zstd_bin = shutil.which("zstd")
    if zstd_bin:
        subprocess.run(
            [zstd_bin, "-19", "-T0", "-f", str(raw_state), "-o", str(dest_zst)],
            cwd=WORKSPACE,
            check=True,
        )
    else:
        with raw_state.open("rb") as src_f, gzip.open(dest_zst, "wb", compresslevel=9) as gz_f:
            shutil.copyfileobj(src_f, gz_f)


def wasm_opt_supports_externref(wasm_opt: str) -> bool:
    ver = subprocess.run(
        [wasm_opt, "--version"],
        cwd=WORKSPACE,
        capture_output=True,
        text=True,
        check=False,
    )
    if ver.returncode != 0:
        return False
    out = f"{ver.stdout} {ver.stderr}"
    match = re.search(r"version\s+(\d+)", out, re.IGNORECASE)
    if not match:
        return False
    major = int(match.group(1))
    if major < 119:
        print(
            f"Skipping wasm-opt version {major} (< 119): older Binaryen rewrites "
            "wasm-bindgen externref tables into funcref"
        )
        return False
    return True


def build_wasm_bundle() -> None:
    installed = subprocess.run(
        ["rustup", "target", "list", "--installed"],
        cwd=WORKSPACE,
        capture_output=True,
        text=True,
        check=False,
    )
    if installed.returncode == 0 and "wasm32-unknown-unknown" not in installed.stdout.splitlines():
        raise SystemExit(
            "Missing Rust target `wasm32-unknown-unknown`. "
            "Install it with: rustup target add wasm32-unknown-unknown"
        )

    wasm_bindgen = os.environ.get("WASM_BINDGEN") or shutil.which("wasm-bindgen")
    if not wasm_bindgen:
        raise SystemExit("Install wasm-bindgen-cli or set WASM_BINDGEN to its executable path")

    subprocess.run(
        [
            "cargo", "build", "--locked",
            "-p", "dl-app",
            "--lib",
            "--release",
            "--target", "wasm32-unknown-unknown",
        ],
        cwd=WORKSPACE,
        check=True,
    )

    pkg_dir = SITE / "pkg"
    if pkg_dir.exists():
        shutil.rmtree(pkg_dir)
    pkg_dir.mkdir(parents=True, exist_ok=True)
    raw_wasm = WORKSPACE / "target/wasm32-unknown-unknown/release/dl_app_lib.wasm"
    subprocess.run(
        [
            wasm_bindgen,
            "--target", "web",
            "--no-typescript",
            "--out-dir", str(pkg_dir),
            str(raw_wasm),
        ],
        cwd=WORKSPACE,
        check=True,
    )

    wasm_opt = os.environ.get("WASM_OPT") or shutil.which("wasm-opt")
    bg_wasm = pkg_dir / "dl_app_lib_bg.wasm"
    if wasm_opt and bg_wasm.is_file() and wasm_opt_supports_externref(wasm_opt):
        opt_tmp = pkg_dir / "dl_app_lib_bg.opt.wasm"
        before = bg_wasm.stat().st_size
        res = subprocess.run(
            [
                wasm_opt,
                "-Oz",
                "--enable-bulk-memory",
                "--enable-nontrapping-float-to-int",
                "--enable-sign-ext",
                "--enable-mutable-globals",
                "--enable-reference-types",
                "--enable-multivalue",
                str(bg_wasm),
                "-o", str(opt_tmp),
            ],
            cwd=WORKSPACE,
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode == 0 and opt_tmp.is_file():
            opt_tmp.replace(bg_wasm)
            after = bg_wasm.stat().st_size
            print(f"wasm-opt: {before / (1024 * 1024):.2f} MiB -> {after / (1024 * 1024):.2f} MiB")
        else:
            if opt_tmp.exists():
                opt_tmp.unlink()
            print(f"WARNING: wasm-opt failed (keeping unoptimized wasm): {res.stderr.strip()}")


def verify_pages_bundle(require_wasm: bool, require_snapshot: bool) -> None:
    required = [
        SITE / ".nojekyll",
        SITE / "index.html",
        SITE / "opfs-sync-worker.js",
        SITE / "dl-vm-worker.js",
        LINUX_DIR / "libv86.js",
        LINUX_DIR / "v86.wasm",
        LINUX_DIR / "seabios.bin",
        LINUX_DIR / "vgabios.bin",
        LINUX_DIR / "fzstd.js",
        LINUX_DIR / "bzImage",
        LINUX_DIR / "initrd.img",
        LINUX_DIR / "rootfs.json",
        LINUX_DIR / "dl-bash",
    ]
    if require_snapshot:
        required.append(LINUX_DIR / "vmstate.bin.zst")
    if require_wasm:
        required.extend([SITE / "pkg/dl_app_lib.js", SITE / "pkg/dl_app_lib_bg.wasm"])

    for path in required:
        if not path.is_file():
            raise RuntimeError(f"Missing required site artifact: {path}")
        if path.name != ".nojekyll" and path.stat().st_size == 0:
            raise RuntimeError(f"Required site artifact is empty: {path}")

    file_count = 0
    total_bytes = 0
    largest_path: Path | None = None
    largest_bytes = 0
    for path in SITE.rglob("*"):
        if not path.is_file():
            continue
        size = path.stat().st_size
        file_count += 1
        total_bytes += size
        if size > largest_bytes:
            largest_bytes = size
            largest_path = path
        if size >= PAGES_MAX_FILE_BYTES:
            raise RuntimeError(
                f"File exceeds GitHub Pages safety threshold (95 MiB): {path} ({size} bytes)"
            )

    if total_bytes >= PAGES_MAX_SITE_BYTES:
        raise RuntimeError(
            f"Site exceeds GitHub Pages safety threshold (950 MiB): {total_bytes} bytes"
        )

    largest_rel = largest_path.relative_to(SITE).as_posix() if largest_path else "none"
    print(
        f"Verified Pages site at {SITE}: {file_count} files, "
        f"{total_bytes / (1024 * 1024):.2f} MiB total, "
        f"largest={largest_rel} ({largest_bytes / (1024 * 1024):.2f} MiB)"
    )


ASSET_VERSION_PLACEHOLDER = "/*__DL_ASSET_VERSIONS__*/ {}"
VERSIONED_SITE_ASSETS = (
    "opfs-sync-worker.js",
    "dl-vm-worker.js",
    "pkg/dl_app_lib.js",
    "pkg/dl_app_lib_bg.wasm",
    "linux/libv86.js",
    "linux/v86.wasm",
    "linux/fzstd.js",
    "linux/seabios.bin",
    "linux/vgabios.bin",
    "linux/vmstate.bin.zst",
    "linux/bzImage",
    "linux/initrd.img",
    "linux/rootfs.json",
    "linux/dl-bash",
)


def stamp_asset_versions() -> None:
    template = (HERE / "index.html").read_text(encoding="utf-8")
    if ASSET_VERSION_PLACEHOLDER not in template:
        raise RuntimeError(
            f"Missing {ASSET_VERSION_PLACEHOLDER!r} placeholder in {HERE / 'index.html'}"
        )
    versions: dict[str, str] = {}
    for rel in VERSIONED_SITE_ASSETS:
        candidate = SITE / rel
        if candidate.is_file():
            versions[rel] = sha256(candidate.read_bytes()).hexdigest()[:12]
    stamped = template.replace(
        ASSET_VERSION_PLACEHOLDER,
        json.dumps(versions, sort_keys=True),
        1,
    )
    (SITE / "index.html").write_text(stamped, encoding="utf-8")


def sync_to_tessera_gen() -> None:
    GEN_WEB.mkdir(parents=True, exist_ok=True)
    for item in SITE.iterdir():
        target = GEN_WEB / item.name
        if item.is_dir():
            if target.exists():
                shutil.rmtree(target)
            shutil.copytree(item, target)
        else:
            shutil.copyfile(item, target)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--only-guest-bins",
        action="store_true",
        help="Only cross-compile and ELF-verify dl-guestd and dl-bash (`i686-unknown-linux-musl`).",
    )
    parser.add_argument(
        "--skip-snapshot",
        action="store_true",
        help="Prepare binaries and flat 9p Alpine rootfs without running headless Node snapshot.",
    )
    parser.add_argument(
        "--build-wasm",
        action="store_true",
        help="Build `dl-app` wasm32-unknown-unknown release bundle into site/pkg/ and verify Pages quotas.",
    )
    parser.add_argument(
        "--sync-gen",
        action="store_true",
        help="Copy staged static assets and Linux runtime into dl-app/gen/web/.",
    )
    args = parser.parse_args()

    zig = os.environ.get("ZIG") or shutil.which("zig")
    if not zig:
        raise SystemExit("Install Zig (>= 0.14) or set ZIG to its executable path")
    zig = str(Path(zig).resolve())

    OUT.mkdir(parents=True, exist_ok=True)
    stage_web_shell_files()
    guestd = build_guestd(zig)
    dl_bash = build_dl_bash(zig)

    if not args.only_guest_bins:
        fetch_v86_and_decoders()
        build_rootfs(guestd, dl_bash)
        if not args.skip_snapshot:
            build_warm_snapshot()

    if args.build_wasm:
        build_wasm_bundle()

    if not args.only_guest_bins:
        stamp_asset_versions()
        verify_pages_bundle(require_wasm=args.build_wasm, require_snapshot=not args.skip_snapshot)

    if args.sync_gen or GEN_WEB.is_dir():
        sync_to_tessera_gen()


if __name__ == "__main__":
    main()

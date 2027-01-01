"""Prepare 64-bit x86_64 Linux guest binaries, stripped Linux 6.12 LTS kernel,
sparse 32 GiB ext4 seed, Alpine initramfs, QEMU-Wasm assets, and WASM site for DaatLocus Web.

Symmetric counterpart to `dl-app/android/prepare.py`:
1. Cross-compiles `dl-guestd.c` to static `x86_64-linux-musl` ELF64 (`EM_X86_64 == 62`) via `zig cc`.
2. Cross-compiles `daat-locus-bash` (`--bin dl-bash`) to static `x86_64-unknown-linux-musl` ELF64
   via `zig cc` + `cargo rustc`, providing all 96 verified `DL.CommandRuntime` applets and
   `tool_port` RPC client support.
3. Fetches and SHA-256-verifies pinned `qemu-system-x86_64.wasm` + `qemu-x86_64.js` (GPL-2.0,
   from `yu314-coder/Bootbox` build of `ktock/qemu-wasm`), PC-BIOS ROMs (`ktock/qemu-wasm`),
   `fzstd` (MIT), Alpine Linux v3.24 `x86_64` minirootfs, and Linux 6.12.20 LTS kernel source.
4. Builds (and content-hash caches) a stripped built-in-driver `x86_64` `bzImage` with
   `dl-app/web/kernel/dl-x86_64.config` and `virtio-blk-trim-doorbell.patch` (zero loadable
   modules, no stack auto-zero/mitigations/paravirt overhead, trailing-4 KiB discard doorbell).
5. Packs the Alpine `x86_64` minirootfs, `/sbin/dl-guestd`, `/dl-bin/dl-bash` + 96 applet
   symlinks, and `/init` into `linux/initrd.img.zst`, and emits a tiny Zstd-compressed sparse
   32 GiB `ext4` extent seed (`linux/ssd-seed.bin.zst`) for first-boot OPFS SSD provisioning.
6. With `--build-wasm`, compiles `dl-app` for `wasm32-unknown-unknown`, runs `wasm-bindgen`
   (and optional `wasm-opt`), writes `.nojekyll`, stamps asset content hashes into `index.html`,
   and verifies GitHub Pages size quotas.
"""

import argparse
from hashlib import sha256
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
import tempfile
import urllib.error
import urllib.request

HERE = Path(__file__).resolve().parent
WORKSPACE = HERE.parents[1]
OUT = WORKSPACE / "target/web-runtime"
SITE = OUT / "site"
LINUX_DIR = SITE / "linux"
THIRD_PARTY = SITE / "third-party"
GEN_WEB = WORKSPACE / "dl-app/gen/web"

ALPINE_BASE = "https://dl-cdn.alpinelinux.org/alpine/v3.24"
ALPINE_VERSION = "3.24.4"
ALPINE_MINIROOTFS_REL = f"releases/x86_64/alpine-minirootfs-{ALPINE_VERSION}-x86_64.tar.gz"
ALPINE_MINIROOTFS_SHA256 = "cdaa38cb8de3537967ee5b6c9b6cd00cc962da2b018e6eea48696bb274923012"

KERNEL_VERSION = "6.12.20"
KERNEL_TARBALL_NAME = f"linux-{KERNEL_VERSION}.tar.xz"
KERNEL_URL = f"https://cdn.kernel.org/pub/linux/kernel/v6.x/{KERNEL_TARBALL_NAME}"
KERNEL_SHA256 = "230e89b07b0ab82e74f07ecc1bee3105dca81d0ef4a97f900929c407249b6ac7"
KERNEL_CONFIG_FRAGMENT = HERE / "kernel/dl-x86_64.config"
KERNEL_TRIM_PATCH = HERE / "kernel/virtio-blk-trim-doorbell.patch"

SSD_DISK_BYTES = 32 * 1024 * 1024 * 1024
SSD_CHUNK_BYTES = 2 * 1024 * 1024
SSD_SEED_MAGIC = b"DLSD0001"

BOOTBOX_COMMIT = "1b73309b4112f92fb259ee85f6fb742415b529f6"
BOOTBOX_RAW_BASE = f"https://raw.githubusercontent.com/yu314-coder/Bootbox/{BOOTBOX_COMMIT}"
QEMU_WASM_COMMIT = "8604ed49a3cde392890b014a8d5a959c8a2fe72a"
QEMU_WASM_RAW_BASE = f"https://raw.githubusercontent.com/ktock/qemu-wasm/{QEMU_WASM_COMMIT}"

QEMU_ASSETS = (
    (f"{BOOTBOX_RAW_BASE}/Bootbox/web/vendor/qemu-aload/out.js", "out.js", "b9d3f344ff4a8ca0758f2922bd78f3f884070a412f426fda0d31a3ade403dd85", LINUX_DIR / "qemu-x86_64.js"),
    (f"{BOOTBOX_RAW_BASE}/Bootbox/web/vendor/qemu-aload/qemu-system-x86_64.wasm", "qemu-system-x86_64.wasm", "cc2f99208a3fd29787e0bf88f83e21333049acc6fa15348321b157cddc9f2991", LINUX_DIR / "qemu-system-x86_64.wasm"),
    (f"{QEMU_WASM_RAW_BASE}/pc-bios/bios-256k.bin", "bios-256k.bin", "f1d4f396011197eb989029659cde250751cc711c336b8fbbe6f77cfe0dc5dcd8", LINUX_DIR / "bios-256k.bin"),
    (f"{QEMU_WASM_RAW_BASE}/pc-bios/vgabios-stdvga.bin", "vgabios-stdvga.bin", "651513519f9e0d5b99d3b051a8f5c68db69e987339b59a441d371068c34c146b", LINUX_DIR / "vgabios-stdvga.bin"),
    (f"{QEMU_WASM_RAW_BASE}/pc-bios/kvmvapic.bin", "kvmvapic.bin", "cdf057a71b07e3b52b19cbe210bdefa59250d01a9810b960f7fe1f98eed95a27", LINUX_DIR / "kvmvapic.bin"),
    (f"{QEMU_WASM_RAW_BASE}/pc-bios/linuxboot_dma.bin", "linuxboot_dma.bin", "9c49e255340c78fc12e54ed043462bca02fb7fca29b7cfab62ff88a5344b6950", LINUX_DIR / "linuxboot_dma.bin"),
    (f"{QEMU_WASM_RAW_BASE}/pc-bios/efi-virtio.rom", "efi-virtio.rom", "26be36901db7f8181c306cc62bd74891d8646528965a78e40cceadba5dd7c8e7", LINUX_DIR / "efi-virtio.rom"),
    (f"{QEMU_WASM_RAW_BASE}/COPYING", "COPYING", "6f04ae8364d0079a192b14635f4b1da294ce18724c034c39a6a41d1b09df6100", THIRD_PARTY / "qemu-LICENSE.txt"),
)

FZSTD_VERSION = "0.1.1"
FZSTD_URL = f"https://cdn.jsdelivr.net/npm/fzstd@{FZSTD_VERSION}/umd/index.js"
FZSTD_SHA256 = "fbea1c25c4413b620ca3f59e6037d9f6c675c5c7f690e4d660143188f686461d"
FZSTD_LICENSE_URL = f"https://cdn.jsdelivr.net/npm/fzstd@{FZSTD_VERSION}/LICENSE"
FZSTD_LICENSE_SHA256 = "62249119bb7df6e54300f37a37145c26a6d4420410aac8881a119c5b427cf751"

V86_COMMIT = "d7a5364d4c760cd9f758a3b5fe6654180f3c1e80"
V86_LICENSE_URL = f"https://raw.githubusercontent.com/copy/v86/{V86_COMMIT}/LICENSE"
V86_LICENSE_SHA256 = "3f61ba65e3215b09ef264ba8d777d73c19644309fbb705967634eb5147e500a0"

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


def fetch_url(url: str, dest: Path, expected_sha256: str | None = None) -> Path:
    if dest.is_file():
        if expected_sha256 is None or sha256(dest.read_bytes()).hexdigest() == expected_sha256:
            return dest
    dest.parent.mkdir(parents=True, exist_ok=True)
    req = urllib.request.Request(url, headers={"User-Agent": "DaatLocus-WebPrepare/3.0"})
    with urllib.request.urlopen(req, timeout=180) as resp:
        data = resp.read()
    if expected_sha256 is not None:
        actual = sha256(data).hexdigest()
        if actual != expected_sha256:
            raise RuntimeError(f"Checksum mismatch for {url}: expected {expected_sha256}, got {actual}")
    dest.write_bytes(data)
    return dest


def build_stripped_kernel() -> Path:
    cache_dir = OUT / "cache/kernel"
    cache_dir.mkdir(parents=True, exist_ok=True)
    config_bytes = KERNEL_CONFIG_FRAGMENT.read_bytes()
    patch_bytes = KERNEL_TRIM_PATCH.read_bytes()
    key = sha256(
        KERNEL_SHA256.encode("ascii") + b"\0" + config_bytes + b"\0" + patch_bytes
    ).hexdigest()[:16]
    cached_bzimage = cache_dir / f"bzImage-{KERNEL_VERSION}-{key}"
    if cached_bzimage.is_file() and cached_bzimage.stat().st_size > 1_000_000:
        print(f"Using cached stripped kernel: {cached_bzimage}")
        return cached_bzimage

    tarball = fetch_url(KERNEL_URL, cache_dir / KERNEL_TARBALL_NAME, KERNEL_SHA256)
    with tempfile.TemporaryDirectory(prefix="dl-kernel-build-") as tmp_root:
        tmp_path = Path(tmp_root)
        subprocess.run(
            ["tar", "-xJf", str(tarball), "-C", str(tmp_path)],
            check=True,
        )
        src_dir = tmp_path / f"linux-{KERNEL_VERSION}"
        subprocess.run(
            ["patch", "-p1", "-d", str(src_dir), "-i", str(KERNEL_TRIM_PATCH)],
            check=True,
        )
        make_env = os.environ.copy()
        make_env["KBUILD_BUILD_USER"] = "daat-locus"
        make_env["KBUILD_BUILD_HOST"] = "build"
        make_env["ARCH"] = "x86_64"
        subprocess.run(["make", "x86_64_defconfig"], cwd=src_dir, env=make_env, check=True)
        subprocess.run(
            ["./scripts/kconfig/merge_config.sh", "-m", ".config", str(KERNEL_CONFIG_FRAGMENT)],
            cwd=src_dir,
            env=make_env,
            check=True,
        )
        subprocess.run(["./scripts/config", "--disable", "WERROR"], cwd=src_dir, env=make_env, check=True)
        subprocess.run(["make", "olddefconfig"], cwd=src_dir, env=make_env, check=True)
        flag_probe = subprocess.run(
            ["gcc", "-x", "c", "-Werror", "-Wno-unterminated-string-initialization", "-c", "/dev/null", "-o", "/dev/null"],
            capture_output=True,
            check=False,
        )
        if flag_probe.returncode == 0:
            existing_kcflags = make_env.get("KCFLAGS", "").strip()
            flag = "-Wno-unterminated-string-initialization"
            make_env["KCFLAGS"] = f"{existing_kcflags} {flag}".strip() if existing_kcflags else flag
        nproc = str(os.cpu_count() or 2)
        subprocess.run(["make", f"-j{nproc}", "bzImage"], cwd=src_dir, env=make_env, check=True)
        built = src_dir / "arch/x86/boot/bzImage"
        if not built.is_file():
            raise RuntimeError(f"Kernel build succeeded without producing {built}")
        shutil.copyfile(built, cached_bzimage)
        print(f"Built stripped Linux {KERNEL_VERSION} bzImage: {cached_bzimage.stat().st_size / (1024 * 1024):.2f} MiB")
    return cached_bzimage


def build_ssd_seed(dest: Path) -> None:
    mkfs_ext4 = shutil.which("mkfs.ext4") or "/usr/sbin/mkfs.ext4"
    if not Path(mkfs_ext4).is_file():
        raise SystemExit("`mkfs.ext4` (e2fsprogs) is required to build linux/ssd-seed.bin.zst")
    zstd_bin = shutil.which("zstd")
    if not zstd_bin:
        raise SystemExit("`zstd` CLI is required to compress linux/ssd-seed.bin.zst")

    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="dl-ssd-seed-") as tmp_root:
        tmp_path = Path(tmp_root)
        img = tmp_path / "ssd.img"
        raw_seed = tmp_path / "ssd-seed.bin"
        with open(img, "wb") as f:
            f.truncate(SSD_DISK_BYTES)
        subprocess.run(
            [
                mkfs_ext4, "-q", "-F",
                "-b", "4096",
                "-i", "65536",
                "-m", "0",
                "-O", "sparse_super2,extent,64bit,flex_bg",
                "-J", "size=16",
                "-L", "dl-ssd",
                "-E", "lazy_itable_init=1,lazy_journal_init=1",
                str(img),
            ],
            check=True,
        )
        extents: list[tuple[int, bytes]] = []
        with open(img, "rb", buffering=0) as f:
            fd = f.fileno()
            pos = 0
            while pos < SSD_DISK_BYTES:
                try:
                    data_pos = os.lseek(fd, pos, os.SEEK_DATA)
                except OSError:
                    break
                try:
                    hole_pos = os.lseek(fd, data_pos, os.SEEK_HOLE)
                except OSError:
                    hole_pos = SSD_DISK_BYTES
                cur = data_pos
                while cur < hole_pos:
                    take = min(hole_pos - cur, SSD_CHUNK_BYTES)
                    payload = os.pread(fd, take, cur)
                    if payload and any(payload):
                        extents.append((cur, payload))
                    cur += take
                pos = hole_pos

        with open(raw_seed, "wb") as out_f:
            out_f.write(struct.pack("<8sQII", SSD_SEED_MAGIC, SSD_DISK_BYTES, SSD_CHUNK_BYTES, len(extents)))
            for off, payload in extents:
                out_f.write(struct.pack("<QI", off, len(payload)))
                out_f.write(payload)

        subprocess.run(
            [zstd_bin, "-19", "-T0", "-q", "-f", str(raw_seed), "-o", str(dest)],
            check=True,
        )
        print(
            f"Built sparse 32 GiB ext4 seed: {len(extents)} extents, "
            f"{raw_seed.stat().st_size / 1024:.1f} KiB raw -> {dest.stat().st_size / 1024:.1f} KiB zst"
        )


def verify_x86_64_static_elf(path: Path) -> None:
    """Verify a static 64-bit little-endian x86_64 (`EM_X86_64 == 62`) Linux ELF binary."""
    data = path.read_bytes()
    if len(data) < 64 or data[:6] != b"\x7fELF\x02\x01":
        raise RuntimeError(f"Expected 64-bit little-endian ELF: {path}")
    e_machine = struct.unpack_from("<H", data, 18)[0]
    if e_machine != 62:
        raise RuntimeError(f"Expected EM_X86_64 (62) ELF machine, got {e_machine}: {path}")
    phoff = struct.unpack_from("<Q", data, 32)[0]
    phentsize, phnum = struct.unpack_from("<HH", data, 54)
    for i in range(phnum):
        p_type = struct.unpack_from("<I", data, phoff + phentsize * i)[0]
        if p_type == 3:  # PT_INTERP
            raise RuntimeError(f"Expected static musl ELF without PT_INTERP dynamic loader: {path}")


def strip_module_signature(raw: bytes) -> bytes:
    """Strip optional Linux PKCS#7 module signature trailer after APK SHA-256 verification.

    Alpine's `linux-virt` config sets `CONFIG_MODULE_SIG=y` without
    `CONFIG_MODULE_SIG_FORCE`, so unsigned modules load cleanly while skipping
    expensive RSA-4096 PKCS#7 verification under Wasm TCG (~112s saved at boot).
    """
    if not raw.endswith(MODULE_SIG_MAGIC):
        return raw
    hdr_end = len(raw) - len(MODULE_SIG_MAGIC)
    hdr_start = hdr_end - 12
    if hdr_start < 64:
        return raw
    _algo, _hash_a, _id_type, signer_len, key_id_len, sig_len = struct.unpack(
        ">BBBBBxxxI", raw[hdr_start:hdr_end]
    )
    total_trailer = len(MODULE_SIG_MAGIC) + 12 + signer_len + key_id_len + sig_len
    if total_trailer >= len(raw) - 64:
        return raw
    stripped = raw[: len(raw) - total_trailer]
    if stripped[:4] != b"\x7fELF":
        return raw
    return stripped


def build_guestd(zig: str) -> Path:
    dest = OUT / "dl-guestd"
    cmd = [
        zig, "cc", "-target", "x86_64-linux-musl",
        "-std=c11", "-O2", "-static",
        "-Wall", "-Wextra", "-Werror",
        "-Wl,--build-id=none,--strip-all",
        str(HERE / "dl-guestd.c"),
        "-o", str(dest),
    ]
    subprocess.run(cmd, cwd=WORKSPACE, check=True)
    verify_x86_64_static_elf(dest)
    return dest


def build_dl_bash(zig: str) -> Path:
    installed = subprocess.run(
        ["rustup", "target", "list", "--installed"],
        cwd=WORKSPACE,
        capture_output=True,
        text=True,
        check=False,
    )
    if installed.returncode == 0 and "x86_64-unknown-linux-musl" not in installed.stdout.splitlines():
        raise SystemExit(
            "Missing Rust target `x86_64-unknown-linux-musl`. "
            "Install it with: rustup target add x86_64-unknown-linux-musl"
        )

    env = os.environ.copy()
    for tool, args in [("cc", "cc -target x86_64-linux-musl"), ("ar", "ar")]:
        if os.name == "nt":
            wrapper = OUT / f"guest-x86_64-{tool}.cmd"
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
            wrapper = OUT / f"guest-x86_64-{tool}"
            if tool == "cc":
                # Zig 0.15.2 (Clang 20) accepts -mavx512f/-mavx512vl without evex512 in flag
                # probes, breaking blake3_avx512.c. QEMU `qemu64` has no AVX-512 anyway, so
                # decline those flags and let blake3 cleanly select its portable path.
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
        env[f"{tool.upper()}_x86_64_unknown_linux_musl"] = str(wrapper)

    env["CRATE_CC_NO_DEFAULTS"] = "1"
    env["CFLAGS_x86_64_unknown_linux_musl"] = "-O2 -fPIC -fno-sanitize=all"

    subprocess.run(
        [
            "cargo", "rustc", "--locked",
            "-p", "daat-locus-bash",
            "--bin", "dl-bash",
            "--release",
            "--target", "x86_64-unknown-linux-musl",
            "--target-dir", str(OUT / "guest"),
            "--",
            "-C", "target-feature=+crt-static",
            "-C", "linker=rust-lld",
            "-C", "linker-flavor=ld.lld",
            "-C", "strip=symbols",
        ],
        cwd=WORKSPACE,
        env=env,
        check=True,
    )
    image = OUT / "guest/x86_64-unknown-linux-musl/release/dl-bash"
    verify_x86_64_static_elf(image)
    staged = OUT / "dl-bash"
    shutil.copyfile(image, staged)
    return staged


def stage_web_shell_files() -> None:
    SITE.mkdir(parents=True, exist_ok=True)
    # Disable Jekyll on GitHub Pages so underscore-prefixed files are served verbatim.
    (SITE / ".nojekyll").write_bytes(b"")
    for filename in (
        "index.html",
        "coi-sw.js",
        "dl-vm-host.html",
        "opfs-sync-worker.js",
        "opfs-disk-worker.js",
        "dl-vm-worker.js",
    ):
        shutil.copyfile(HERE / filename, SITE / filename)
    # Remove stale legacy v86 and duplicate artifacts if reusing target/web-runtime/site.
    for stale in (
        LINUX_DIR / "libv86.js",
        LINUX_DIR / "v86.wasm",
        LINUX_DIR / "seabios.bin",
        LINUX_DIR / "vgabios.bin",
        LINUX_DIR / "vmstate.bin.zst",
        LINUX_DIR / "initrd.img",
        LINUX_DIR / "rootfs.json",
        LINUX_DIR / "dl-bash",
    ):
        if stale.exists():
            stale.unlink()
    stale_flat = LINUX_DIR / "rootfs-flat"
    if stale_flat.exists():
        shutil.rmtree(stale_flat)


def fetch_qemu_and_decoders() -> None:
    LINUX_DIR.mkdir(parents=True, exist_ok=True)
    THIRD_PARTY.mkdir(parents=True, exist_ok=True)

    cache = OUT / "cache/qemu"
    for url, cache_name, digest, target in QEMU_ASSETS:
        shutil.copyfile(fetch_url(url, cache / cache_name, digest), target)

    (THIRD_PARTY / "qemu-source.txt").write_text(
        f"QEMU Wasm PC-BIOS and COPYING (GPL-2.0): https://github.com/ktock/qemu-wasm/tree/{QEMU_WASM_COMMIT}\n"
        f"Compiled qemu-system-x86_64.wasm and out.js (GPL-2.0, engine/qemu-wasm): "
        f"https://github.com/yu314-coder/Bootbox/tree/{BOOTBOX_COMMIT}\n",
        encoding="utf-8",
    )

    cache_fzstd = OUT / "cache/fzstd"
    shutil.copyfile(fetch_url(FZSTD_URL, cache_fzstd / "fzstd.js", FZSTD_SHA256), LINUX_DIR / "fzstd.js")
    shutil.copyfile(
        fetch_url(FZSTD_LICENSE_URL, cache_fzstd / "LICENSE", FZSTD_LICENSE_SHA256),
        THIRD_PARTY / "fzstd-LICENSE.txt",
    )
    cache_v86 = OUT / "cache/v86"
    shutil.copyfile(
        fetch_url(V86_LICENSE_URL, cache_v86 / "LICENSE", V86_LICENSE_SHA256),
        THIRD_PARTY / "v86-LICENSE.txt",
    )


class CpioNewcBuilder:
    """Deterministic SVR4 `newc` (`070701`) cpio builder for the x86_64 initramfs."""

    def __init__(self) -> None:
        self._buf = bytearray()
        self._next_ino = 1
        self._dirs: set[str] = set()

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

    def ensure_dir(self, path: str, mode: int = 0o755) -> None:
        clean = path.strip("/")
        if not clean:
            return
        cur = ""
        for seg in clean.split("/"):
            cur = f"{cur}/{seg}" if cur else seg
            if cur not in self._dirs:
                self._dirs.add(cur)
                self._append_entry(cur, stat.S_IFDIR | (mode & 0o7777), b"", nlink=2)

    def add_file(self, path: str, data: bytes, mode: int = 0o644) -> None:
        clean = path.strip("/")
        if "/" in clean:
            self.ensure_dir(clean.rsplit("/", 1)[0], 0o755)
        self._append_entry(clean, stat.S_IFREG | (mode & 0o7777), data, nlink=1)

    def add_symlink(self, path: str, target: str) -> None:
        clean = path.strip("/")
        if "/" in clean:
            self.ensure_dir(clean.rsplit("/", 1)[0], 0o755)
        self._append_entry(clean, stat.S_IFLNK | 0o777, target.encode("utf-8"), nlink=1)

    def write_zstd(self, dest: Path) -> None:
        self._append_entry("TRAILER!!!", 0, b"", nlink=1)
        dest.parent.mkdir(parents=True, exist_ok=True)
        zstd_bin = shutil.which("zstd")
        if not zstd_bin:
            raise SystemExit("`zstd` CLI is required to compress initrd.img.zst")
        raw_tmp = dest.with_suffix(".cpio.tmp")
        try:
            raw_tmp.write_bytes(self._buf)
            subprocess.run(
                [zstd_bin, "-19", "-T0", "-q", "-f", str(raw_tmp), "-o", str(dest)],
                cwd=WORKSPACE,
                check=True,
            )
        finally:
            if raw_tmp.exists():
                raw_tmp.unlink()


def build_initramfs(guestd_bin: Path, dl_bash_bin: Path) -> None:
    cache = OUT / "cache/alpine"
    minirootfs = fetch_url(
        f"{ALPINE_BASE}/{ALPINE_MINIROOTFS_REL}",
        cache / PurePosixPath(ALPINE_MINIROOTFS_REL).name,
        ALPINE_MINIROOTFS_SHA256,
    )
    bzimage_path = build_stripped_kernel()
    shutil.copyfile(bzimage_path, LINUX_DIR / "bzImage")
    build_ssd_seed(LINUX_DIR / "ssd-seed.bin.zst")
    THIRD_PARTY.mkdir(parents=True, exist_ok=True)
    (THIRD_PARTY / "alpine-source.txt").write_text(
        f"Alpine Linux {ALPINE_VERSION} x86_64: {ALPINE_BASE}/releases/x86_64/\n"
        f"Linux kernel {KERNEL_VERSION} (GPL-2.0): {KERNEL_URL}\n",
        encoding="utf-8",
    )

    cpio = CpioNewcBuilder()
    extracted_files: dict[str, bytes] = {}
    written_paths: set[str] = set()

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
                cpio.ensure_dir(clean, member.mode & 0o7777)
            elif member.issym():
                if clean not in written_paths:
                    written_paths.add(clean)
                    cpio.add_symlink(clean, member.linkname)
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
                if clean not in written_paths:
                    written_paths.add(clean)
                    cpio.add_file(clean, data, member.mode & 0o7777)

    for d, mode in (
        ("dev", 0o755),
        ("dev/pts", 0o755),
        ("proc", 0o555),
        ("sys", 0o555),
        ("tmp", 0o1777),
        ("mnt/host9p", 0o755),
        ("mnt/ssd", 0o755),
        ("root", 0o700),
        ("workspaces", 0o755),
        ("dl-bin", 0o755),
        ("dl-port", 0o755),
    ):
        cpio.ensure_dir(d, mode)

    cpio.add_file("sbin/dl-guestd", guestd_bin.read_bytes(), 0o755)
    cpio.add_file("dl-bin/dl-bash", dl_bash_bin.read_bytes(), 0o755)
    for applet in DL_COMMAND_CATALOG:
        if applet != "dl-bash":
            cpio.add_symlink(f"dl-bin/{applet}", "/dl-bin/dl-bash")

    cpio.add_file("etc/resolv.conf", b"nameserver 192.168.86.1\n", 0o644)
    cpio.add_file("etc/hosts", b"127.0.0.1 localhost\n::1 localhost\n", 0o644)
    cpio.add_file("etc/hostname", b"daat-locus\n", 0o644)
    cpio.add_symlink("init", "/sbin/dl-guestd")
    cpio.write_zstd(LINUX_DIR / "initrd.img.zst")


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


def verify_pages_bundle(require_wasm: bool) -> None:
    required = [
        SITE / ".nojekyll",
        SITE / "index.html",
        SITE / "coi-sw.js",
        SITE / "dl-vm-host.html",
        SITE / "opfs-sync-worker.js",
        SITE / "opfs-disk-worker.js",
        SITE / "dl-vm-worker.js",
        LINUX_DIR / "qemu-x86_64.js",
        LINUX_DIR / "qemu-system-x86_64.wasm",
        LINUX_DIR / "fzstd.js",
        LINUX_DIR / "bios-256k.bin",
        LINUX_DIR / "vgabios-stdvga.bin",
        LINUX_DIR / "kvmvapic.bin",
        LINUX_DIR / "linuxboot_dma.bin",
        LINUX_DIR / "efi-virtio.rom",
        LINUX_DIR / "bzImage",
        LINUX_DIR / "initrd.img.zst",
        LINUX_DIR / "ssd-seed.bin.zst",
    ]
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
ASSET_SIZE_PLACEHOLDER = "/*__DL_ASSET_SIZES__*/ {}"
VERSIONED_SITE_ASSETS = (
    "coi-sw.js",
    "dl-vm-host.html",
    "opfs-sync-worker.js",
    "opfs-disk-worker.js",
    "dl-vm-worker.js",
    "pkg/dl_app_lib.js",
    "pkg/dl_app_lib_bg.wasm",
    "linux/qemu-x86_64.js",
    "linux/qemu-system-x86_64.wasm",
    "linux/fzstd.js",
    "linux/bios-256k.bin",
    "linux/vgabios-stdvga.bin",
    "linux/kvmvapic.bin",
    "linux/linuxboot_dma.bin",
    "linux/efi-virtio.rom",
    "linux/bzImage",
    "linux/initrd.img.zst",
    "linux/ssd-seed.bin.zst",
)


def stamp_asset_versions() -> None:
    template = (HERE / "index.html").read_text(encoding="utf-8")
    if ASSET_VERSION_PLACEHOLDER not in template:
        raise RuntimeError(
            f"Missing {ASSET_VERSION_PLACEHOLDER!r} placeholder in {HERE / 'index.html'}"
        )
    if ASSET_SIZE_PLACEHOLDER not in template:
        raise RuntimeError(
            f"Missing {ASSET_SIZE_PLACEHOLDER!r} placeholder in {HERE / 'index.html'}"
        )
    versions: dict[str, str] = {}
    sizes: dict[str, int] = {}
    for rel in VERSIONED_SITE_ASSETS:
        candidate = SITE / rel
        if candidate.is_file():
            versions[rel] = sha256(candidate.read_bytes()).hexdigest()[:12]
            sizes[rel] = candidate.stat().st_size
    stamped = template.replace(
        ASSET_VERSION_PLACEHOLDER,
        json.dumps(versions, sort_keys=True),
        1,
    ).replace(
        ASSET_SIZE_PLACEHOLDER,
        json.dumps(sizes, sort_keys=True),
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
        help="Only cross-compile and ELF-verify dl-guestd and dl-bash (`x86_64-unknown-linux-musl`).",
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
        fetch_qemu_and_decoders()
        build_initramfs(guestd, dl_bash)

    if args.build_wasm:
        build_wasm_bundle()

    if not args.only_guest_bins:
        stamp_asset_versions()
        verify_pages_bundle(require_wasm=args.build_wasm)

    if args.sync_gen or GEN_WEB.is_dir():
        sync_to_tessera_gen()


if __name__ == "__main__":
    main()

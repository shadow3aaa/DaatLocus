"""Prepare ARM64 Linux inputs for the normal Tessera Android build."""
import copy
import gzip
from hashlib import sha256
import os
from pathlib import Path, PurePosixPath
import shlex
import shutil
import struct
import subprocess
import tarfile
import urllib.request
import zipfile

HERE = Path(__file__).resolve().parent
WORKSPACE = HERE.parents[1]
OUT = WORKSPACE / "target/android-runtime"
ALPINE = "https://dl-cdn.alpinelinux.org/alpine/v3.24/"
UPROOT = "5d6aa7ccfe1e308f903b47b882e94f15b6dae2a7"
UPROOT_SHA = "ffaf78fa0a11bbfed4e9bbbb8eaae653c528cf40a24318040721b1a6dc73805a"


def download(url, digest, path):
    if not path.is_file() or sha256(path.read_bytes()).hexdigest() != digest:
        with urllib.request.urlopen(url, timeout=90) as response:
            data = response.read()
        if sha256(data).hexdigest() != digest:
            raise RuntimeError(f"Checksum mismatch: {url}")
        path.write_bytes(data)
    return path


def elf(path):
    data = path.read_bytes()
    if data[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", data, 18)[0] != 183:
        raise RuntimeError(f"Expected a Linux ARM64 ELF: {path}")
    phoff = struct.unpack_from("<Q", data, 32)[0]
    entsize, count = struct.unpack_from("<HH", data, 54)
    for i in range(count):
        typ, _, off, address, _, _, _, align = struct.unpack_from("<IIQQQQQQ", data, phoff + entsize * i)
        if typ == 3 or (typ == 1 and (align < 16384 or (address - off) % 16384)):
            raise RuntimeError(f"Expected static, 16 KiB-compatible ELF: {path}")


def uproot(zig):
    src = OUT / f"uproot-{UPROOT}" / "src"
    archive = download(f"https://codeload.github.com/wahyuzero/uproot/zip/{UPROOT}", UPROOT_SHA, OUT / "uproot.zip")
    with zipfile.ZipFile(archive) as source:
        source.extractall(OUT)
    assets = OUT / "assets/third-party"
    assets.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src.parent / "LICENSE", assets / "uProot-LICENSE.txt")
    (assets / "uProot-source.txt").write_text(f"uProot source: https://github.com/wahyuzero/uproot/tree/{UPROOT}\n", encoding="utf-8")
    dest = OUT / "jni/arm64-v8a/libuproot.so"
    dest.parent.mkdir(parents=True, exist_ok=True)
    cmd = [zig, "cc", "-target", "aarch64-linux-gnu"]
    common = ["-O2", "-nostdlib", "-ffreestanding", "-fno-pie", "-fno-stack-protector",
              "-fno-asynchronous-unwind-tables", "-fno-unwind-tables", "-fno-builtin",
              "-fomit-frame-pointer", "-mgeneral-regs-only", "-ffixed-x28"]
    files = "start.S svc_bridge.S util.c elf_loader.c vfs_cache.c vfs.c vproc.c vshm.c vnet.c seccomp_bpf.c sigsys.c main.c svc_patch.c".split()
    subprocess.run(cmd + common + files + ["-static", "-Wl,--build-id=none,-z,max-page-size=65536,-T,link.ld,--strip-all",
                                          "-o", str(dest)], cwd=src, check=True)
    elf(dest)


def shell(zig):
    env = os.environ.copy()
    for name, args in [("cc", "cc -target aarch64-linux-musl"), ("ar", "ar")]:
        if os.name == "nt":
            wrapper = OUT / f"guest-{name}.cmd"
            wrapper.write_text(f'@"{zig}" {args} %*\n', encoding="utf-8")
        else:
            wrapper = OUT / f"guest-{name}"
            wrapper.write_text(f'#!/bin/sh\nexec {shlex.quote(zig)} {args} "$@"\n', encoding="utf-8")
            wrapper.chmod(0o755)
        env[f"{name.upper()}_aarch64_unknown_linux_musl"] = str(wrapper)
    env["CRATE_CC_NO_DEFAULTS"] = "1"
    env["CFLAGS_aarch64_unknown_linux_musl"] = "-O2 -fno-sanitize=all"
    subprocess.run(["cargo", "rustc", "--locked", "-p", "daat-locus-bash", "--bin", "dl-bash", "--release",
                    "--target", "aarch64-unknown-linux-musl", "--target-dir", str(OUT / "guest"), "--",
                    "-C", "linker=rust-lld", "-C", "linker-flavor=ld.lld",
                    "-C", "link-arg=-z", "-C", "link-arg=max-page-size=16384"],
                   cwd=WORKSPACE, env=env, check=True)
    image = OUT / "guest/aarch64-unknown-linux-musl/release/dl-bash"
    elf(image)
    shutil.copyfile(image, OUT / "dl-bash")


def rootfs():
    # APK v2 archives contain gzipped tar streams. Copy payload members, not
    # package scripts, preserving guest permissions and symlinks on Windows too.
    inputs = [line.split() for line in (HERE / "alpine.lock").read_text().splitlines() if line and not line.startswith("#")]
    staged = OUT / "rootfs.new"
    with staged.open("wb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as compressed, \
            tarfile.open(fileobj=compressed, mode="w|") as output:
        seen = set()
        for digest, location in inputs:
            path = download(ALPINE + location, digest, OUT / PurePosixPath(location).name)
            with tarfile.open(path, ignore_zeros=True) as source:
                for entry in source:
                    name = PurePosixPath(entry.name)
                    if not name.parts or name.parts[0].startswith(".") or name.is_absolute() or ".." in name.parts:
                        continue
                    if not (entry.isfile() or entry.isdir() or entry.issym()):
                        raise RuntimeError(f"Unsupported rootfs entry: {entry.name}")
                    item = copy.copy(entry)
                    item.name = name.as_posix()
                    item.pax_headers = {}
                    item.mode &= 0o777
                    item.uid = item.gid = item.mtime = 0
                    item.uname = item.gname = ""
                    if item.isdir() and item.name in seen:
                        continue
                    seen.add(item.name)
                    output.addfile(item, source.extractfile(entry) if item.isfile() else None)
        for directory in ("workspace", "dl-bin", "dl-port", "dev", "proc", "sys"):
            if directory not in seen:
                entry = tarfile.TarInfo(directory)
                entry.type = tarfile.DIRTYPE
                entry.mode = 0o755
                output.addfile(entry)
    staged.replace(OUT / "rootfs.tar.gz")
    (OUT / "rootfs.version").write_text(sha256((OUT / "rootfs.tar.gz").read_bytes()).hexdigest() + "\n")
    shutil.copyfile(HERE / "alpine.lock", OUT / "assets/third-party/alpine.lock")


if __name__ == "__main__":
    zig = os.environ.get("ZIG") or shutil.which("zig")
    if not zig:
        raise SystemExit("Install Zig 0.15.2 or set ZIG to its executable path")
    zig = str(Path(zig).resolve())
    OUT.mkdir(parents=True, exist_ok=True)
    uproot(zig)
    rootfs()
    shell(zig)

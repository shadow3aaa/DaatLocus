// Dedicated `v86` WASM Linux VM Worker for DaatLocus Web (`backend/src/terminal/wasm_linux.rs`).
//
// Responsibilities:
// 1. Boots `v86` (BSD-2-Clause x86-to-WASM JIT) in a Dedicated Web Worker without
//    requiring `SharedArrayBuffer` or `COOP`/`COEP` headers.
// 2. Restores a warm Zstandard/Gzip/raw Linux VM snapshot (`vmstate.bin.zst`) in
//    <300 ms with `dl-guestd` already listening on raw `/dev/ttyS0` (or cold-boots
//    `bzImage` + `initrd` when no snapshot URL is configured).
// 3. Bridges `virtio-9p` (`host9p`, mounted with `cache=none`) across 4 namespaces:
//    - `/workspace`: active Session OPFS workspace directory (`DL.Terminal.wasmWorkspaceMount`)
//    - `/root`: persistent guest home in OPFS `linux-home/` (`DL.Terminal.guestHome`)
//    - `/dl-bin`: read-only `dl-bash` (`i686-unknown-linux-musl`) + 96 `DL.CommandRuntime` applets
//    - `/dl-port`: zero-polling launch-scoped RPC bridge (`requests`, `responses`, `bin/*`)
//      forwarding `daat-locus-bash::tool_port` JSON frames to `dl-backend` on the main thread.
// 4. Routes `/dev/ttyS0` binary multiplexed frames (`[0xD1, 0x4C, tag, handle_id, len, payload]`)
//    with paced UART input feeding and epoch tagging (`bootEpoch`).

"use strict";

const MAGIC_0 = 0xD1;
const MAGIC_1 = 0x4C;
const HEADER_LEN = 11;
const MAX_FRAME_PAYLOAD = 65536;

// All 96 verified `DL.CommandRuntime` applets served by `/dl-bin/dl-bash`.
const DL_COMMAND_CATALOG = [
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
    "whoami", "yes", "["
];

const S_IFMT = 0xF000;
const S_IFDIR = 0x4000;
const S_IFREG = 0x8000;
const S_IFLNK = 0xA000;

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder("utf-8");

let currentBootEpoch = 0;
let emulator = null;
let opfsRootHandle = null;
let opfsWorkspacesRoot = null;
let opfsLinuxHome = null;
let activeWorkspaceName = null;
let activeWorkspaceHandle = null;
let suppressOpfsMirror = false;

/** Sequential queue for OPFS write-through mutations from `virtio-9p`. */
let opfsSyncQueue = Promise.resolve();

/** @type {Map<string, { requestsOffset: number, reqInodeId: number, respInodeId: number }>} */
const activeToolPorts = new Map();

/** Incoming `/dev/ttyS0` byte accumulator for `dl-guestd` frame parsing. */
let rxBuffer = new Uint8Array(HEADER_LEN + MAX_FRAME_PAYLOAD * 2);
let rxLen = 0;

/** Paced outgoing `/dev/ttyS0` byte queue to avoid 16550A UART FIFO overruns. */
const txChunks = [];
let txPumpScheduled = false;

function enqueueOpfsTask(fn) {
    opfsSyncQueue = opfsSyncQueue.then(fn).catch((err) => {
        console.warn("[dl-vm-worker] OPFS sync warning:", err);
    });
    return opfsSyncQueue;
}

async function fetchBinaryAsset(url) {
    const resp = await fetch(url, { credentials: "same-origin" });
    if (!resp.ok) {
        throw new Error(`HTTP ${resp.status} loading ${url}`);
    }
    return await resp.arrayBuffer();
}

async function decompressSnapshotIfNeeded(arrayBuffer, fzstdUrl) {
    const bytes = new Uint8Array(arrayBuffer);
    if (bytes.byteLength >= 4 &&
        bytes[0] === 0x28 && bytes[1] === 0xB5 && bytes[2] === 0x2F && bytes[3] === 0xFD) {
        // Zstandard magic `0xFD2FB528` (little-endian).
        if (typeof self.DecompressionStream === "function") {
            try {
                const ds = new self.DecompressionStream("zstd");
                const blob = new Blob([bytes]);
                const decompressed = await new Response(blob.stream().pipeThrough(ds)).arrayBuffer();
                return decompressed;
            } catch (_) {
                // Fall through to bundled `fzstd` pure-JS decoder.
            }
        }
        if (!self.fzstd && fzstdUrl) {
            self.importScripts(fzstdUrl);
        }
        if (self.fzstd && typeof self.fzstd.decompress === "function") {
            const out = self.fzstd.decompress(bytes);
            return out.buffer.slice(out.byteOffset, out.byteOffset + out.byteLength);
        }
        throw new Error("Zstandard snapshot decompression requires fzstd.js or browser DecompressionStream('zstd')");
    }
    if (bytes.byteLength >= 2 && bytes[0] === 0x1F && bytes[1] === 0x8B) {
        // Gzip magic `0x1F 0x8B`.
        if (typeof self.DecompressionStream !== "function") {
            throw new Error("DecompressionStream('gzip') is unavailable in this browser");
        }
        const ds = new self.DecompressionStream("gzip");
        const blob = new Blob([bytes]);
        return await new Response(blob.stream().pipeThrough(ds)).arrayBuffer();
    }
    return arrayBuffer;
}

let opfsInitPromise = null;
let opfsInitRootName = null;

async function initOpfsHandles(opfsRootDirName) {
    const targetName = opfsRootDirName || "daat-locus-v1";
    if (opfsInitPromise && opfsInitRootName === targetName) {
        return await opfsInitPromise;
    }
    opfsInitRootName = targetName;
    opfsInitPromise = (async () => {
        if (!self.navigator || !self.navigator.storage || typeof self.navigator.storage.getDirectory !== "function") {
            opfsRootHandle = null;
            opfsWorkspacesRoot = null;
            opfsLinuxHome = null;
            return;
        }
        try {
            const storageRoot = await self.navigator.storage.getDirectory();
            opfsRootHandle = await storageRoot.getDirectoryHandle(targetName, { create: true });
            opfsWorkspacesRoot = await opfsRootHandle.getDirectoryHandle("workspaces", { create: true });
            opfsLinuxHome = await opfsRootHandle.getDirectoryHandle("linux-home", { create: true });
        } catch (_) {
            opfsRootHandle = null;
            opfsWorkspacesRoot = null;
            opfsLinuxHome = null;
        }
    })();
    return await opfsInitPromise;
}

function parseGuestHomeRel(wsName) {
    if (typeof wsName !== "string") return null;
    if (wsName === "/root") return "";
    if (!wsName.startsWith("/root/")) return null;
    const rest = wsName.slice("/root/".length);
    if (!rest) return null;
    const parts = rest.split("/");
    for (const p of parts) {
        if (!p || p === "." || p === ".." || p.includes("\\") || p.includes("\0") || p.includes(":")) {
            return null;
        }
    }
    return parts.join("/");
}

function validateHomeRelSubpath(rawRel, requireNonEmpty) {
    const raw = String(rawRel || "");
    if (raw.includes("\\") || raw.includes("\0") || raw.includes(":")) return null;
    const rawSegments = raw.split("/");
    if (rawSegments.some((s) => s === "." || s === "..")) return null;
    const parts = rawSegments.filter(Boolean);
    if (requireNonEmpty && parts.length === 0) return null;
    return parts;
}

function reset9pWorkspaceNode(fs, targetGuestPath) {
    const existing = fs.SearchPath("/workspace");
    if (existing && existing.id !== -1) {
        const inode = fs.inodes[existing.id];
        if (inode && (inode.mode & S_IFMT) === S_IFDIR) {
            clear9pDirectoryChildren(fs, "/workspace");
        }
        try {
            fs.Unlink(0, "workspace");
        } catch (_) {
            if (fs.inodes[0] && fs.inodes[0].direntries instanceof Map) {
                fs.inodes[0].direntries.delete("workspace");
            }
        }
    }
    if (targetGuestPath) {
        ensure9pDir(fs, targetGuestPath);
        fs.CreateSymlink("workspace", 0, targetGuestPath);
    } else {
        ensure9pDir(fs, "/workspace");
    }
}

// ============================================================================
// `v86` `fs9p` Virtual Tree Helpers & Live OPFS / `/dl-port` Hooks
// ============================================================================

function ensure9pDir(fs, fullPath) {
    const parts = fullPath.split("/").filter(Boolean);
    let parentId = 0;
    let accum = "";
    for (const part of parts) {
        accum += "/" + part;
        const found = fs.SearchPath(accum);
        if (found && found.id !== -1) {
            parentId = found.id;
        } else {
            parentId = fs.CreateDirectory(part, parentId);
        }
    }
    return parentId;
}

function write9pBinaryFile(fs, fullPath, uint8, mode) {
    const parts = fullPath.split("/").filter(Boolean);
    if (parts.length === 0) return -1;
    const leaf = parts.pop();
    const parentPath = "/" + parts.join("/");
    const parentId = parts.length === 0 ? 0 : ensure9pDir(fs, parentPath);
    const existing = fs.SearchPath(fullPath);
    let inodeId;
    if (existing && existing.id !== -1) {
        inodeId = existing.id;
        const copy = new Uint8Array(uint8.byteLength);
        copy.set(uint8);
        fs.inodedata[inodeId] = copy;
        const inode = fs.inodes[inodeId];
        if (inode) {
            inode.size = copy.byteLength;
            if (typeof mode === "number") {
                inode.mode = S_IFREG | (mode & 0o7777);
            }
        }
    } else {
        const copy = new Uint8Array(uint8.byteLength);
        copy.set(uint8);
        inodeId = fs.CreateBinaryFile(leaf, parentId, copy);
        const inode = fs.inodes[inodeId];
        if (inode && typeof mode === "number") {
            inode.mode = S_IFREG | (mode & 0o7777);
        }
    }
    return inodeId;
}

function ensure9pSymlink(fs, fullPath, target) {
    const existing = fs.SearchPath(fullPath);
    if (existing && existing.id !== -1) {
        return existing.id;
    }
    const parts = fullPath.split("/").filter(Boolean);
    const leaf = parts.pop();
    const parentId = parts.length === 0 ? 0 : ensure9pDir(fs, "/" + parts.join("/"));
    return fs.CreateSymlink(leaf, parentId, target);
}

function clear9pDirectoryChildren(fs, dirPath) {
    const found = fs.SearchPath(dirPath);
    if (!found || found.id === -1) return;
    const dirId = found.id;
    const inode = fs.inodes[dirId];
    if (!inode || !inode.direntries) return;

    // `v86` `FS` stores directory children in `inode.direntries` (`Map<string, number>`).
    if (inode.direntries instanceof Map) {
        const names = Array.from(inode.direntries.keys()).filter((n) => n !== "." && n !== "..");
        for (const name of names) {
            const childId = inode.direntries.get(name);
            const child = fs.inodes[childId];
            if (child && (child.mode & S_IFMT) === S_IFDIR) {
                clear9pDirectoryChildren(fs, `${dirPath}/${name}`);
            }
            try {
                fs.Unlink(dirId, name);
            } catch (_) {
                inode.direntries.delete(name);
            }
        }
    }
}

function resolve9pPath(fs, inodeId) {
    if (inodeId === 0) return "/";
    // Walk parent pointers (`direntries.get("..")` or `fs.GetParent`) up to root 0.
    const segments = [];
    let cur = inodeId;
    let guard = 0;
    while (cur > 0 && guard++ < 64) {
        let parentId = -1;
        const curInode = fs.inodes[cur];
        if (
            curInode &&
            (curInode.mode & S_IFMT) === S_IFDIR &&
            curInode.direntries instanceof Map &&
            curInode.direntries.has("..")
        ) {
            parentId = curInode.direntries.get("..");
        } else if (
            typeof fs.GetParent === "function" &&
            curInode &&
            (curInode.mode & S_IFMT) === S_IFDIR
        ) {
            const candidate = fs.GetParent(cur);
            if (typeof candidate === "number" && candidate >= 0) {
                parentId = candidate;
            }
        }
        if (typeof parentId !== "number" || parentId < 0) {
            // Scan directory inodes to locate parent entry.
            for (let i = 0; i < fs.inodes.length; i++) {
                const candidate = fs.inodes[i];
                if (candidate && candidate.direntries instanceof Map) {
                    for (const [entryName, childId] of candidate.direntries.entries()) {
                        if (entryName !== "." && entryName !== ".." && childId === cur) {
                            segments.push(entryName);
                            parentId = i;
                            break;
                        }
                    }
                    if (parentId >= 0) break;
                }
            }
            if (parentId < 0) return null;
        } else {
            const parentInode = fs.inodes[parentId];
            let foundName = null;
            if (parentInode && parentInode.direntries instanceof Map) {
                for (const [entryName, childId] of parentInode.direntries.entries()) {
                    if (entryName !== "." && entryName !== ".." && childId === cur) {
                        foundName = entryName;
                        break;
                    }
                }
            }
            if (!foundName) return null;
            segments.push(foundName);
        }
        cur = parentId;
    }
    if (cur !== 0) return null;
    segments.reverse();
    return "/" + segments.join("/");
}

async function readOpfsFileBytes(fileHandle) {
    if (typeof fileHandle.createSyncAccessHandle === "function") {
        try {
            const sync = await fileHandle.createSyncAccessHandle();
            try {
                const sz = sync.getSize();
                const bytes = new Uint8Array(sz);
                if (sz > 0) sync.read(bytes, { at: 0 });
                return bytes;
            } finally {
                sync.close();
            }
        } catch (_) {
            // Fall through to async `getFile()` when exclusive sync lock is unavailable.
        }
    }
    const file = await fileHandle.getFile();
    return new Uint8Array(await file.arrayBuffer());
}

async function hydrate9pFromOpfsDir(fs, mountPrefix, dirHandle) {
    if (!dirHandle || typeof dirHandle.entries !== "function") return;
    suppressOpfsMirror = true;
    try {
        ensure9pDir(fs, mountPrefix);
        for await (const [name, handle] of dirHandle.entries()) {
            const childVirtualPath = `${mountPrefix}/${name}`;
            if (handle.kind === "directory") {
                ensure9pDir(fs, childVirtualPath);
                await hydrate9pFromOpfsDir(fs, childVirtualPath, handle);
            } else if (handle.kind === "file") {
                const bytes = await readOpfsFileBytes(handle);
                write9pBinaryFile(fs, childVirtualPath, bytes, 0o644);
            }
        }
    } finally {
        suppressOpfsMirror = false;
    }
}

const unsyncedOpfsPaths = new Set();

function opfsDirtyKey(rootHandle, relPath) {
    const scope = rootHandle === opfsLinuxHome ? "root" : (activeWorkspaceName || "");
    return `${scope}:${relPath}`;
}

async function persistOpfsFile(rootHandle, relPath, uint8Data) {
    if (!rootHandle) return;
    const parts = relPath.split("/").filter(Boolean);
    if (parts.length === 0) return;
    const normRel = parts.join("/");
    const dirtyKey = opfsDirtyKey(rootHandle, normRel);
    const leaf = parts.pop();
    let dir = rootHandle;
    for (const seg of parts) {
        if (seg === "." || seg === "..") return;
        dir = await dir.getDirectoryHandle(seg, { create: true });
    }
    const fileHandle = await dir.getFileHandle(leaf, { create: true });
    if (typeof fileHandle.createSyncAccessHandle === "function") {
        try {
            const sync = await fileHandle.createSyncAccessHandle();
            try {
                sync.truncate(0);
                if (uint8Data.byteLength > 0) {
                    sync.write(uint8Data, { at: 0 });
                }
                sync.flush();
            } finally {
                sync.close();
            }
            unsyncedOpfsPaths.delete(dirtyKey);
            return;
        } catch (_) {
            // Fall through to `createWritable()` if another tab holds an exclusive lock.
        }
    }
    if (typeof fileHandle.createWritable === "function") {
        try {
            const writable = await fileHandle.createWritable();
            try {
                await writable.write(uint8Data);
            } finally {
                await writable.close();
            }
            unsyncedOpfsPaths.delete(dirtyKey);
            return;
        } catch (_) {
            // Fall back to live in-memory `fs9p` state when OPFS is unwritable.
        }
    }
    unsyncedOpfsPaths.add(dirtyKey);
}

async function persistOpfsDir(rootHandle, relPath) {
    if (!rootHandle) return;
    const parts = relPath.split("/").filter(Boolean);
    let dir = rootHandle;
    for (const seg of parts) {
        if (seg === "." || seg === "..") return;
        dir = await dir.getDirectoryHandle(seg, { create: true });
    }
}

async function removeOpfsEntry(rootHandle, relPath) {
    if (!rootHandle) return;
    const parts = relPath.split("/").filter(Boolean);
    if (parts.length === 0) return;
    unsyncedOpfsPaths.delete(opfsDirtyKey(rootHandle, parts.join("/")));
    const leaf = parts.pop();
    let dir = rootHandle;
    try {
        for (const seg of parts) {
            dir = await dir.getDirectoryHandle(seg, { create: false });
        }
        await dir.removeEntry(leaf, { recursive: true });
    } catch (_) {}
}

function drainToolPortRequests(fs, token, portState) {
    const raw = fs.inodedata[portState.reqInodeId];
    const inode = fs.inodes[portState.reqInodeId];
    if (!raw || !inode) return;
    const total = Math.min(inode.size, raw.byteLength);
    let scan = portState.requestsOffset;
    while (scan < total) {
        let nl = -1;
        for (let i = scan; i < total; i++) {
            if (raw[i] === 0x0A) {
                nl = i;
                break;
            }
        }
        if (nl === -1) break;
        const lineBytes = raw.subarray(scan, nl);
        const line = textDecoder.decode(lineBytes);
        scan = nl + 1;
        if (line.length > 0) {
            self.postMessage({
                type: "tool_port_request",
                bootEpoch: currentBootEpoch,
                token,
                line,
            });
        }
    }
    portState.requestsOffset = scan;
}

function on9pInodeMutated(fs, inodeId) {
    if (suppressOpfsMirror) return;
    const fullPath = resolve9pPath(fs, inodeId);
    if (!fullPath) return;

    if (fullPath.startsWith("/dl-port/")) {
        const rest = fullPath.slice("/dl-port/".length);
        const slash = rest.indexOf("/");
        if (slash > 0) {
            const token = rest.slice(0, slash);
            const sub = rest.slice(slash + 1);
            if (sub === "requests") {
                const state = activeToolPorts.get(token);
                if (state) {
                    drainToolPortRequests(fs, token, state);
                }
            }
        }
        return;
    }

    const inode = fs.inodes[inodeId];
    const raw = fs.inodedata[inodeId];
    const size = inode ? inode.size : 0;
    const snapshot = raw ? new Uint8Array(raw.subarray(0, size)) : new Uint8Array(0);

    if (fullPath.startsWith("/workspace/") && activeWorkspaceHandle) {
        const rel = fullPath.slice("/workspace/".length);
        const targetHandle = activeWorkspaceHandle;
        enqueueOpfsTask(() => persistOpfsFile(targetHandle, rel, snapshot));
    } else if (fullPath.startsWith("/root/") && opfsLinuxHome) {
        const rel = fullPath.slice("/root/".length);
        enqueueOpfsTask(() => persistOpfsFile(opfsLinuxHome, rel, snapshot));
    }
}

function install9pStorageDedup(fs) {
    if (!fs || !fs.storage || fs.storage.__dlDeduped || typeof fs.storage.load_from_server !== "function") {
        return;
    }
    fs.storage.__dlDeduped = true;
    const origLoadFromServer = fs.storage.load_from_server.bind(fs.storage);
    const inflight = new Map();
    fs.storage.load_from_server = function (name, size) {
        const key = String(name);
        if (inflight.has(key)) {
            return inflight.get(key);
        }
        const promise = Promise.resolve()
            .then(() => origLoadFromServer(name, size))
            .finally(() => {
                inflight.delete(key);
            });
        inflight.set(key, promise);
        return promise;
    };
    // `v86` calls `storage.uncache(sha256sum)` on every `CloseInode`, which would
    // re-fetch immutable `rootfs-flat` chunks (`dl-bash`, `busybox`, `ld-musl`) repeatedly.
    // Modified files shadow the base chunk in `fs.inodedata[inodeId]` (`status = 0`).
    if (typeof fs.storage.uncache === "function") {
        fs.storage.uncache = function () {};
    }
}

function install9pInterceptors(fs) {
    if (!fs || fs.__dlHooked) return;
    fs.__dlHooked = true;

    if (typeof fs.Write === "function") {
        const origWrite = fs.Write.bind(fs);
        fs.Write = async function (id, offset, count, buffer) {
            const res = await origWrite(id, offset, count, buffer);
            on9pInodeMutated(fs, id);
            return res;
        };
    }

    if (typeof fs.ChangeSize === "function") {
        const origChangeSize = fs.ChangeSize.bind(fs);
        fs.ChangeSize = async function (id, newSize) {
            const res = await origChangeSize(id, newSize);
            on9pInodeMutated(fs, id);
            return res;
        };
    }

    if (typeof fs.CreateFile === "function") {
        const origCreateFile = fs.CreateFile.bind(fs);
        fs.CreateFile = function (filename, parentId) {
            const id = origCreateFile(filename, parentId);
            on9pInodeMutated(fs, id);
            return id;
        };
    }

    if (typeof fs.CreateDirectory === "function") {
        const origCreateDir = fs.CreateDirectory.bind(fs);
        fs.CreateDirectory = function (filename, parentId) {
            const id = origCreateDir(filename, parentId);
            if (!suppressOpfsMirror) {
                const fullPath = resolve9pPath(fs, id);
                if (fullPath && fullPath.startsWith("/workspace/") && activeWorkspaceHandle) {
                    const rel = fullPath.slice("/workspace/".length);
                    const targetHandle = activeWorkspaceHandle;
                    enqueueOpfsTask(() => persistOpfsDir(targetHandle, rel));
                } else if (fullPath && fullPath.startsWith("/root/") && opfsLinuxHome) {
                    const rel = fullPath.slice("/root/".length);
                    enqueueOpfsTask(() => persistOpfsDir(opfsLinuxHome, rel));
                }
            }
            return id;
        };
    }

    if (typeof fs.Unlink === "function") {
        const origUnlink = fs.Unlink.bind(fs);
        fs.Unlink = function (parentId, name) {
            const parentPath = suppressOpfsMirror ? null : resolve9pPath(fs, parentId);
            const res = origUnlink(parentId, name);
            if (!suppressOpfsMirror && parentPath) {
                const fullPath = parentPath === "/" ? `/${name}` : `${parentPath}/${name}`;
                if (fullPath.startsWith("/workspace/") && activeWorkspaceHandle) {
                    const rel = fullPath.slice("/workspace/".length);
                    const targetHandle = activeWorkspaceHandle;
                    enqueueOpfsTask(() => removeOpfsEntry(targetHandle, rel));
                } else if (fullPath.startsWith("/root/") && opfsLinuxHome) {
                    const rel = fullPath.slice("/root/".length);
                    enqueueOpfsTask(() => removeOpfsEntry(opfsLinuxHome, rel));
                }
            }
            return res;
        };
    }

    if (typeof fs.Rename === "function") {
        const origRename = fs.Rename.bind(fs);
        fs.Rename = async function (oldDirId, oldName, newDirId, newName) {
            const oldParent = suppressOpfsMirror ? null : resolve9pPath(fs, oldDirId);
            const res = await origRename(oldDirId, oldName, newDirId, newName);
            if (!suppressOpfsMirror) {
                if (oldParent) {
                    const oldFull = oldParent === "/" ? `/${oldName}` : `${oldParent}/${oldName}`;
                    if (oldFull.startsWith("/workspace/") && activeWorkspaceHandle) {
                        const targetHandle = activeWorkspaceHandle;
                        enqueueOpfsTask(() => removeOpfsEntry(targetHandle, oldFull.slice("/workspace/".length)));
                    } else if (oldFull.startsWith("/root/") && opfsLinuxHome) {
                        enqueueOpfsTask(() => removeOpfsEntry(opfsLinuxHome, oldFull.slice("/root/".length)));
                    }
                }
                const newParent = resolve9pPath(fs, newDirId);
                if (newParent) {
                    const newFull = newParent === "/" ? `/${newName}` : `${newParent}/${newName}`;
                    const found = fs.SearchPath(newFull);
                    if (found && found.id !== -1) {
                        on9pInodeMutated(fs, found.id);
                    }
                }
            }
            return res;
        };
    }
}

async function populateDlBinIfNeeded(fs, dlBashUrl) {
    suppressOpfsMirror = true;
    try {
        ensure9pDir(fs, "/workspace");
        ensure9pDir(fs, "/root");
        ensure9pDir(fs, "/dl-bin");
        ensure9pDir(fs, "/dl-port");

        const existingBash = fs.SearchPath("/dl-bin/dl-bash");
        if ((!existingBash || existingBash.id === -1) && dlBashUrl) {
            const bashBuf = await fetchBinaryAsset(dlBashUrl);
            write9pBinaryFile(fs, "/dl-bin/dl-bash", new Uint8Array(bashBuf), 0o755);
        }
        const checkPrimary = fs.SearchPath("/dl-bin/dl-bash");
        if (checkPrimary && checkPrimary.id !== -1) {
            for (const applet of DL_COMMAND_CATALOG) {
                if (applet === "dl-bash") continue;
                ensure9pSymlink(fs, `/dl-bin/${applet}`, "/dl-bin/dl-bash");
            }
        }
    } finally {
        suppressOpfsMirror = false;
    }
}

// ============================================================================
// `/dev/ttyS0` Binary Multiplexer Frame Parser & Paced Sender
// ============================================================================

function appendRxByte(byte) {
    if (rxLen >= rxBuffer.byteLength) {
        const next = new Uint8Array(rxBuffer.byteLength * 2);
        next.set(rxBuffer.subarray(0, rxLen));
        rxBuffer = next;
    }
    rxBuffer[rxLen++] = byte & 0xFF;

    let consumed = 0;
    while (rxLen - consumed >= HEADER_LEN) {
        if (rxBuffer[consumed] !== MAGIC_0 || rxBuffer[consumed + 1] !== MAGIC_1) {
            consumed++;
            continue;
        }
        const tag = rxBuffer[consumed + 2];
        const view = new DataView(rxBuffer.buffer, rxBuffer.byteOffset + consumed, HEADER_LEN);
        const handleId = view.getUint32(3, true);
        const payloadLen = view.getUint32(7, true);
        if (payloadLen > MAX_FRAME_PAYLOAD) {
            consumed += 2;
            continue;
        }
        if (rxLen - consumed < HEADER_LEN + payloadLen) {
            break;
        }
        const payloadCopy = rxBuffer.slice(consumed + HEADER_LEN, consumed + HEADER_LEN + payloadLen);
        consumed += HEADER_LEN + payloadLen;
        self.postMessage(
            {
                type: "guest_frame",
                bootEpoch: currentBootEpoch,
                tag,
                handleId,
                payload: payloadCopy.buffer,
            },
            [payloadCopy.buffer]
        );
    }

    if (consumed > 0) {
        if (consumed < rxLen) {
            rxBuffer.copyWithin(0, consumed, rxLen);
        }
        rxLen -= consumed;
    }
}

function pumpSerialTx() {
    txPumpScheduled = false;
    if (!emulator || txChunks.length === 0) return;

    // If `v86` exposes `serial_send_bytes(0, Uint8Array)`, send directly into UART ring;
    // otherwise feed paced slices via `bus.send("serial0-input", byte)`.
    const BATCH_BYTES = 1024;
    let budget = BATCH_BYTES;
    while (txChunks.length > 0 && budget > 0) {
        const front = txChunks[0];
        if (typeof emulator.serial_send_bytes === "function") {
            txChunks.shift();
            emulator.serial_send_bytes(0, front.data.subarray(front.offset));
            continue;
        }
        const remaining = front.data.byteLength - front.offset;
        const n = Math.min(remaining, budget);
        for (let i = 0; i < n; i++) {
            emulator.bus.send("serial0-input", front.data[front.offset + i]);
        }
        front.offset += n;
        budget -= n;
        if (front.offset >= front.data.byteLength) {
            txChunks.shift();
        }
    }

    if (txChunks.length > 0 && !txPumpScheduled) {
        txPumpScheduled = true;
        setTimeout(pumpSerialTx, 2);
    }
}

function sendSerialBytes(uint8) {
    if (!emulator) return;
    const copy = new Uint8Array(uint8.byteLength);
    copy.set(uint8);
    txChunks.push({ data: copy, offset: 0 });
    if (!txPumpScheduled) {
        txPumpScheduled = true;
        pumpSerialTx();
    }
}

// ============================================================================
// Worker Command Handlers
// ============================================================================

async function handleBoot(msg) {
    const bootEpoch = msg.bootEpoch;
    currentBootEpoch = bootEpoch;
    activeToolPorts.clear();
    rxLen = 0;
    txChunks.length = 0;

    if (emulator) {
        try {
            await emulator.destroy();
        } catch (_) {}
        emulator = null;
    }

    const cfg = msg.config || {};
    await initOpfsHandles(cfg.opfsRootDir);

    if (typeof WebAssembly !== "object" || typeof WebAssembly.compile !== "function") {
        throw new Error("WebAssembly dynamic JIT compilation is disabled in this browser environment");
    }

    const V86Ctor = self.V86 || self.V86Starter;
    if (!V86Ctor) {
        if (!cfg.v86JsUrl) {
            throw new Error("Missing libv86.js URL in WasmTerminalOptions");
        }
        self.importScripts(cfg.v86JsUrl);
    }
    const ResolvedV86 = self.V86 || self.V86Starter;
    if (typeof ResolvedV86 !== "function") {
        throw new Error("libv86.js did not export V86 constructor");
    }

    let initialState = null;
    if (cfg.vmstateUrl) {
        const rawState = await fetchBinaryAsset(cfg.vmstateUrl);
        initialState = await decompressSnapshotIfNeeded(rawState, cfg.fzstdUrl || cfg.fzstdJsUrl);
    }

    const v86Options = {
        wasm_path: cfg.v86WasmUrl,
        memory_size: 512 * 1024 * 1024,
        vga_memory_size: 2 * 1024 * 1024,
        bios: cfg.biosUrl ? { url: cfg.biosUrl } : undefined,
        vga_bios: cfg.vgaBiosUrl ? { url: cfg.vgaBiosUrl } : undefined,
        filesystem: (cfg.rootfsJsonUrl && cfg.rootfsFlatUrl)
            ? { basefs: cfg.rootfsJsonUrl, baseurl: cfg.rootfsFlatUrl }
            : {},
        autostart: false,
        disable_keyboard: true,
        disable_mouse: true,
        disable_speaker: true,
        uart1: true,
        uart2: true,
    };

    if (cfg.networkRelayUrl) {
        v86Options.network_relay_url = cfg.networkRelayUrl;
    }

    if (initialState) {
        v86Options.initial_state = { buffer: initialState };
    } else if (cfg.bzimageUrl) {
        v86Options.bzimage = { url: cfg.bzimageUrl };
        if (cfg.initrdUrl) {
            v86Options.initrd = { url: cfg.initrdUrl };
        }
        v86Options.cmdline =
            "rw root=host9p rootfstype=9p rootflags=trans=virtio,version=9p2000.L,cache=none,msize=65536 " +
            "console=ttyS1 tsc=reliable mitigations=off random.trust_cpu=on init=/sbin/dl-guestd";
    } else {
        throw new Error("Neither vmstate snapshot nor bzImage kernel URL was configured");
    }

    const instance = new ResolvedV86(v86Options);
    emulator = instance;

    instance.add_listener("serial0-output-byte", (byte) => {
        if (bootEpoch !== currentBootEpoch) return;
        appendRxByte(byte);
    });

    await new Promise((resolve, reject) => {
        let settled = false;
        const timer = setTimeout(() => {
            if (!settled) {
                settled = true;
                reject(new Error("v86 emulator initialization timed out"));
            }
        }, 120000);

        instance.add_listener("emulator-loaded", () => {
            if (!settled) {
                settled = true;
                clearTimeout(timer);
                resolve();
            }
        });
        instance.add_listener("emulator-error", (err) => {
            if (!settled) {
                settled = true;
                clearTimeout(timer);
                reject(err instanceof Error ? err : new Error(String(err)));
            }
        });
    });

    if (instance.fs9p) {
        install9pStorageDedup(instance.fs9p);
        install9pInterceptors(instance.fs9p);
        await populateDlBinIfNeeded(instance.fs9p, cfg.dlBashUrl);
        if (opfsLinuxHome) {
            await hydrate9pFromOpfsDir(instance.fs9p, "/root", opfsLinuxHome);
        }
    }

    instance.run();

    self.postMessage({
        type: "vm_loaded",
        bootEpoch,
        snapshotRestored: Boolean(initialState),
    });
}

async function handleSwitchWorkspace(msg) {
    if (msg.bootEpoch !== currentBootEpoch || !emulator || !emulator.fs9p) {
        self.postMessage({
            type: "workspace_switched",
            bootEpoch: msg.bootEpoch,
            reqId: msg.reqId,
            ok: false,
            error: "VM is not booted",
        });
        return;
    }
    await opfsSyncQueue;
    const wsName = String(msg.workspaceDir || "default");
    const homeRel = parseGuestHomeRel(wsName);
    if (homeRel !== null) {
        const targetGuestPath = homeRel ? `/root/${homeRel}` : "/root";
        if (activeWorkspaceName !== wsName) {
            suppressOpfsMirror = true;
            try {
                reset9pWorkspaceNode(emulator.fs9p, targetGuestPath);
            } finally {
                suppressOpfsMirror = false;
            }
            activeWorkspaceHandle = null;
            if (opfsLinuxHome && homeRel) {
                await persistOpfsDir(opfsLinuxHome, homeRel);
            }
            activeWorkspaceName = wsName;
        }
        if (Array.isArray(msg.hostFiles)) {
            for (const item of msg.hostFiles) {
                if (item && typeof item.path === "string" && item.data) {
                    const bytes = item.data instanceof Uint8Array ? item.data : new Uint8Array(item.data);
                    const rel = item.path.replace(/^\/+/, "");
                    suppressOpfsMirror = true;
                    try {
                        write9pBinaryFile(emulator.fs9p, `${targetGuestPath}/${rel}`, bytes, 0o644);
                    } finally {
                        suppressOpfsMirror = false;
                    }
                    if (opfsLinuxHome) {
                        const opfsRel = homeRel ? `${homeRel}/${rel}` : rel;
                        await persistOpfsFile(opfsLinuxHome, opfsRel, bytes);
                    }
                }
            }
        }
    } else {
        if (activeWorkspaceName !== wsName) {
            suppressOpfsMirror = true;
            try {
                reset9pWorkspaceNode(emulator.fs9p, null);
            } finally {
                suppressOpfsMirror = false;
            }
            if (opfsWorkspacesRoot) {
                activeWorkspaceHandle = await opfsWorkspacesRoot.getDirectoryHandle(wsName, { create: true });
                await hydrate9pFromOpfsDir(emulator.fs9p, "/workspace", activeWorkspaceHandle);
            } else {
                activeWorkspaceHandle = null;
            }
            activeWorkspaceName = wsName;
        }
        if (Array.isArray(msg.hostFiles)) {
            for (const item of msg.hostFiles) {
                if (item && typeof item.path === "string" && item.data) {
                    const bytes = item.data instanceof Uint8Array ? item.data : new Uint8Array(item.data);
                    const rel = item.path.replace(/^\/+/, "");
                    suppressOpfsMirror = true;
                    try {
                        write9pBinaryFile(emulator.fs9p, `/workspace/${rel}`, bytes, 0o644);
                    } finally {
                        suppressOpfsMirror = false;
                    }
                    if (activeWorkspaceHandle) {
                        await persistOpfsFile(activeWorkspaceHandle, rel, bytes);
                    }
                }
            }
        }
    }
    self.postMessage({
        type: "workspace_switched",
        bootEpoch: msg.bootEpoch,
        reqId: msg.reqId,
        ok: true,
        workspaceDir: wsName,
    });
}

async function handleReadWorkspaceFile(msg) {
    await opfsSyncQueue;
    const wsName = String(msg.workspaceDir || activeWorkspaceName || "default");
    const relPath = String(msg.relPath || "").replace(/^\/+/, "");
    const normRel = relPath.split("/").filter(Boolean).join("/");
    const homeRel = parseGuestHomeRel(wsName);
    const opfsBaseRoot = homeRel !== null ? opfsLinuxHome : opfsWorkspacesRoot;
    const opfsRel = homeRel !== null ? (homeRel ? `${homeRel}/${normRel}` : normRel) : normRel;
    const dirtyKey = homeRel !== null ? `root:${opfsRel}` : `${wsName}:${normRel}`;
    const guestFilePath =
        homeRel !== null
            ? `${homeRel ? `/root/${homeRel}` : "/root"}/${relPath}`
            : `/workspace/${relPath}`;
    const canFallback9p = Boolean(
        emulator && emulator.fs9p && (homeRel !== null || wsName === activeWorkspaceName)
    );
    const skipOpfs = canFallback9p && unsyncedOpfsPaths.has(dirtyKey);

    if (opfsBaseRoot && !skipOpfs) {
        try {
            let dir =
                homeRel !== null
                    ? opfsBaseRoot
                    : await opfsBaseRoot.getDirectoryHandle(wsName, { create: false });
            const parts = opfsRel.split("/").filter(Boolean);
            const leaf = parts.pop();
            for (const seg of parts) {
                dir = await dir.getDirectoryHandle(seg, { create: false });
            }
            const fileHandle = await dir.getFileHandle(leaf, { create: false });
            const rawBytes = await readOpfsFileBytes(fileHandle);
            const arr =
                rawBytes.byteOffset === 0 && rawBytes.byteLength === rawBytes.buffer.byteLength
                    ? rawBytes
                    : rawBytes.slice();
            const buf = arr.buffer;
            self.postMessage(
                {
                    type: "workspace_file",
                    bootEpoch: msg.bootEpoch,
                    reqId: msg.reqId,
                    ok: true,
                    data: buf,
                },
                [buf]
            );
            return;
        } catch (err) {
            if (!canFallback9p) {
                self.postMessage({
                    type: "workspace_file",
                    bootEpoch: msg.bootEpoch,
                    reqId: msg.reqId,
                    ok: false,
                    error: err && err.message ? err.message : String(err),
                });
                return;
            }
        }
    }

    if (canFallback9p) {
        const found = emulator.fs9p.SearchPath(guestFilePath);
        if (found && found.id !== -1) {
            const inode = emulator.fs9p.inodes[found.id];
            const raw = emulator.fs9p.inodedata[found.id];
            const sz = inode ? inode.size : 0;
            const copy = raw ? raw.slice(0, sz) : new Uint8Array(0);
            self.postMessage(
                {
                    type: "workspace_file",
                    bootEpoch: msg.bootEpoch,
                    reqId: msg.reqId,
                    ok: true,
                    data: copy.buffer,
                },
                [copy.buffer]
            );
            return;
        }
    }

    self.postMessage({
        type: "workspace_file",
        bootEpoch: msg.bootEpoch,
        reqId: msg.reqId,
        ok: false,
        error: "File not found in workspace",
    });
}

async function handleWriteWorkspaceFile(msg) {
    await opfsSyncQueue;
    const wsName = String(msg.workspaceDir || activeWorkspaceName || "default");
    const relPath = String(msg.relPath || "").replace(/^\/+/, "");
    const bytes = msg.data instanceof Uint8Array ? msg.data : new Uint8Array(msg.data || []);
    const homeRel = parseGuestHomeRel(wsName);

    if (homeRel !== null) {
        const opfsRel = homeRel ? `${homeRel}/${relPath}` : relPath;
        if (opfsLinuxHome) {
            await persistOpfsFile(opfsLinuxHome, opfsRel, bytes);
        }
        if (emulator && emulator.fs9p) {
            const guestFilePath = `${homeRel ? `/root/${homeRel}` : "/root"}/${relPath}`;
            suppressOpfsMirror = true;
            try {
                write9pBinaryFile(emulator.fs9p, guestFilePath, bytes, 0o644);
            } finally {
                suppressOpfsMirror = false;
            }
        }
    } else {
        if (opfsWorkspacesRoot) {
            const wsDir = await opfsWorkspacesRoot.getDirectoryHandle(wsName, { create: true });
            await persistOpfsFile(wsDir, relPath, bytes);
        }
        if (emulator && emulator.fs9p && wsName === activeWorkspaceName) {
            suppressOpfsMirror = true;
            try {
                write9pBinaryFile(emulator.fs9p, `/workspace/${relPath}`, bytes, 0o644);
            } finally {
                suppressOpfsMirror = false;
            }
        }
    }
    self.postMessage({
        type: "workspace_file_written",
        bootEpoch: msg.bootEpoch,
        reqId: msg.reqId,
        ok: true,
    });
}

async function handleListHomeDirs(msg) {
    const reqId = msg.reqId;
    const parts = validateHomeRelSubpath(msg.relPath, false);
    if (parts === null) {
        self.postMessage({ type: "home_dirs", reqId, ok: false, error: "Invalid guest directory" });
        return;
    }
    try {
        await initOpfsHandles(msg.opfsRootDir);
        await opfsSyncQueue;
        if (!emulator && !opfsLinuxHome) {
            await workerCmdQueue;
        }
        if (emulator && emulator.fs9p) {
            const fs = emulator.fs9p;
            const targetPath = parts.length > 0 ? `/root/${parts.join("/")}` : "/root";
            const found = fs.SearchPath(targetPath);
            if (!found || found.id === -1) {
                self.postMessage({ type: "home_dirs", reqId, ok: false, error: "Directory not found" });
                return;
            }
            const inode = fs.inodes[found.id];
            if (!inode || (inode.mode & S_IFMT) !== S_IFDIR) {
                self.postMessage({ type: "home_dirs", reqId, ok: false, error: "Not a directory" });
                return;
            }
            const dirs = [];
            if (inode.direntries instanceof Map) {
                for (const [entryName, childId] of inode.direntries.entries()) {
                    if (
                        entryName === "." ||
                        entryName === ".." ||
                        entryName.includes("/") ||
                        entryName.includes(":") ||
                        entryName.includes("\0")
                    ) {
                        continue;
                    }
                    const child = fs.inodes[childId];
                    if (child && (child.mode & S_IFMT) === S_IFDIR) {
                        dirs.push(entryName);
                    }
                }
            }
            dirs.sort();
            self.postMessage({ type: "home_dirs", reqId, ok: true, dirs });
            return;
        }
        if (opfsLinuxHome) {
            let dir = opfsLinuxHome;
            for (const seg of parts) {
                dir = await dir.getDirectoryHandle(seg, { create: false });
            }
            const dirs = [];
            if (typeof dir.entries === "function") {
                for await (const [entryName, handle] of dir.entries()) {
                    if (
                        handle.kind === "directory" &&
                        entryName !== "." &&
                        entryName !== ".." &&
                        !entryName.includes("/") &&
                        !entryName.includes(":") &&
                        !entryName.includes("\0")
                    ) {
                        dirs.push(entryName);
                    }
                }
            }
            dirs.sort();
            self.postMessage({ type: "home_dirs", reqId, ok: true, dirs });
            return;
        }
        self.postMessage({ type: "home_dirs", reqId, ok: false, error: "Guest filesystem is unavailable" });
    } catch (err) {
        self.postMessage({
            type: "home_dirs",
            reqId,
            ok: false,
            error: err && err.message ? err.message : String(err),
        });
    }
}

async function handleCreateHomeDir(msg) {
    const reqId = msg.reqId;
    const parts = validateHomeRelSubpath(msg.relPath, true);
    if (parts === null) {
        self.postMessage({ type: "home_dir_created", reqId, ok: false, error: "Invalid directory name" });
        return;
    }
    const leaf = parts[parts.length - 1];
    const parentParts = parts.slice(0, -1);
    try {
        await initOpfsHandles(msg.opfsRootDir);
        await opfsSyncQueue;
        if (!emulator && !opfsLinuxHome) {
            await workerCmdQueue;
        }
        if (emulator && emulator.fs9p) {
            const fs = emulator.fs9p;
            const parentPath = parentParts.length > 0 ? `/root/${parentParts.join("/")}` : "/root";
            const fullPath = `/root/${parts.join("/")}`;
            const parentFound = fs.SearchPath(parentPath);
            if (!parentFound || parentFound.id === -1) {
                self.postMessage({ type: "home_dir_created", reqId, ok: false, error: "Parent directory not found" });
                return;
            }
            const parentInode = fs.inodes[parentFound.id];
            if (!parentInode || (parentInode.mode & S_IFMT) !== S_IFDIR) {
                self.postMessage({ type: "home_dir_created", reqId, ok: false, error: "Parent path is not a directory" });
                return;
            }
            const existing = fs.SearchPath(fullPath);
            if (existing && existing.id !== -1) {
                self.postMessage({ type: "home_dir_created", reqId, ok: false, error: "Directory already exists" });
                return;
            }
            suppressOpfsMirror = true;
            try {
                fs.CreateDirectory(leaf, parentFound.id);
            } finally {
                suppressOpfsMirror = false;
            }
            if (opfsLinuxHome) {
                await persistOpfsDir(opfsLinuxHome, parts.join("/"));
            }
            self.postMessage({ type: "home_dir_created", reqId, ok: true });
            return;
        }
        if (opfsLinuxHome) {
            let dir = opfsLinuxHome;
            for (const seg of parentParts) {
                dir = await dir.getDirectoryHandle(seg, { create: false });
            }
            let exists = false;
            try {
                await dir.getDirectoryHandle(leaf, { create: false });
                exists = true;
            } catch (_) {}
            if (!exists) {
                try {
                    await dir.getFileHandle(leaf, { create: false });
                    exists = true;
                } catch (_) {}
            }
            if (exists) {
                self.postMessage({ type: "home_dir_created", reqId, ok: false, error: "Directory already exists" });
                return;
            }
            await dir.getDirectoryHandle(leaf, { create: true });
            self.postMessage({ type: "home_dir_created", reqId, ok: true });
            return;
        }
        self.postMessage({ type: "home_dir_created", reqId, ok: false, error: "Guest filesystem is unavailable" });
    } catch (err) {
        self.postMessage({
            type: "home_dir_created",
            reqId,
            ok: false,
            error: err && err.message ? err.message : String(err),
        });
    }
}

function handlePortOpen(msg) {
    if (msg.bootEpoch !== currentBootEpoch || !emulator || !emulator.fs9p) return;
    const fs = emulator.fs9p;
    const token = String(msg.token);
    const portBase = `/dl-port/${token}`;
    suppressOpfsMirror = true;
    try {
        ensure9pDir(fs, portBase);
        ensure9pDir(fs, `${portBase}/bin`);
        const reqInodeId = write9pBinaryFile(fs, `${portBase}/requests`, new Uint8Array(0), 0o600);
        const respInodeId = write9pBinaryFile(fs, `${portBase}/responses`, new Uint8Array(0), 0o600);
        const commands = Array.isArray(msg.commands) ? msg.commands : [];
        for (const cmd of commands) {
            if (typeof cmd === "string" && cmd.length > 0 && !cmd.includes("/")) {
                ensure9pSymlink(fs, `${portBase}/bin/${cmd}`, "/dl-bin/dl-bash");
            }
        }
        activeToolPorts.set(token, {
            requestsOffset: 0,
            reqInodeId,
            respInodeId,
        });
    } finally {
        suppressOpfsMirror = false;
    }
}

function handlePortResponse(msg) {
    if (msg.bootEpoch !== currentBootEpoch || !emulator || !emulator.fs9p) return;
    const fs = emulator.fs9p;
    const token = String(msg.token);
    const state = activeToolPorts.get(token);
    if (!state) return;

    const lineText = String(msg.line).endsWith("\n") ? String(msg.line) : `${msg.line}\n`;
    const encoded = textEncoder.encode(lineText);
    const existing = fs.inodedata[state.respInodeId] || new Uint8Array(0);
    const inode = fs.inodes[state.respInodeId];
    const oldSize = inode ? inode.size : existing.byteLength;
    const combined = new Uint8Array(oldSize + encoded.byteLength);
    combined.set(existing.subarray(0, oldSize), 0);
    combined.set(encoded, oldSize);
    fs.inodedata[state.respInodeId] = combined;
    if (inode) {
        inode.size = combined.byteLength;
    }
}

function handlePortClose(msg) {
    if (msg.bootEpoch !== currentBootEpoch || !emulator || !emulator.fs9p) return;
    const fs = emulator.fs9p;
    const token = String(msg.token);
    activeToolPorts.delete(token);
    suppressOpfsMirror = true;
    try {
        clear9pDirectoryChildren(fs, `/dl-port/${token}`);
        const parent = fs.SearchPath("/dl-port");
        if (parent && parent.id !== -1) {
            try {
                fs.Unlink(parent.id, token);
            } catch (_) {}
        }
    } finally {
        suppressOpfsMirror = false;
    }
}

let workerCmdQueue = Promise.resolve();

self.onmessage = (event) => {
    const msg = event.data;
    if (!msg || typeof msg.op !== "string") return;

    // Folder browsing / creation run directly without blocking behind `boot` snapshot download.
    if (msg.op === "list_home_dirs") {
        void handleListHomeDirs(msg);
        return;
    }
    if (msg.op === "create_home_dir") {
        void handleCreateHomeDir(msg);
        return;
    }

    // Fast-path `port_response` and `guest_frame` still wait behind any pending
    // `boot` or `switch_workspace` OPFS hydration in `workerCmdQueue` so `/workspace`
    // and `/dl-port/<token>` are guaranteed populated before `TAG_SPAWN` executes.
    workerCmdQueue = workerCmdQueue.then(async () => {
        try {
            switch (msg.op) {
                case "boot":
                    await handleBoot(msg);
                    break;
                case "switch_workspace":
                    await handleSwitchWorkspace(msg);
                    break;
                case "read_workspace_file":
                    await handleReadWorkspaceFile(msg);
                    break;
                case "write_workspace_file":
                    await handleWriteWorkspaceFile(msg);
                    break;
                case "guest_frame":
                    if (msg.bootEpoch === currentBootEpoch && msg.frame) {
                        const bytes = msg.frame instanceof Uint8Array ? msg.frame : new Uint8Array(msg.frame);
                        sendSerialBytes(bytes);
                    }
                    break;
                case "port_open":
                    handlePortOpen(msg);
                    break;
                case "port_response":
                    handlePortResponse(msg);
                    break;
                case "port_close":
                    handlePortClose(msg);
                    break;
                default:
                    break;
            }
        } catch (err) {
            const detail = err && err.message ? err.message : String(err);
            if (msg.op === "boot") {
                self.postMessage({
                    type: "vm_boot_error",
                    bootEpoch: msg.bootEpoch,
                    error: detail,
                });
            } else {
                self.postMessage({
                    type: "vm_fault",
                    bootEpoch: currentBootEpoch,
                    error: detail,
                });
            }
        }
    });
};

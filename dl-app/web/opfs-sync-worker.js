// Dedicated OPFS Persistence Worker for DaatLocus Web (`backend/src/web_vfs.rs`).
//
// Executes ordered FIFO `FileSystemSyncAccessHandle` operations so `rusqlite`
// on the main WASM UI thread retains rollback-journal atomic commit consistency
// (`PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;`)
// without requiring `SharedArrayBuffer` or `COOP`/`COEP` HTTP headers.

"use strict";

const SQLITE_IOERR = 10;
const SQLITE_FULL = 13;

let rootDirHandle = null;
let configDirHandle = null;
let workspacesDirHandle = null;

/** @type {Map<string, FileSystemSyncAccessHandle>} */
const openHandles = new Map();

/** Strict FIFO promise chain guaranteeing sequential execution of all OPFS mutations. */
let opQueue = Promise.resolve();

function classifyOpfsError(err) {
    const name = (err && err.name) ? String(err.name) : "";
    const message = (err && err.message) ? String(err.message) : String(err);
    if (name === "QuotaExceededError" || /quota/i.test(message)) {
        return { sqliteCode: SQLITE_FULL, message: `OPFS storage quota exceeded: ${message}` };
    }
    return { sqliteCode: SQLITE_IOERR, message: `OPFS I/O error (${name || "Error"}): ${message}` };
}

async function getOrOpenSyncHandle(dirHandle, filename, create) {
    if (dirHandle === rootDirHandle && openHandles.has(filename)) {
        return openHandles.get(filename);
    }
    const fileHandle = await dirHandle.getFileHandle(filename, { create });
    if (typeof fileHandle.createSyncAccessHandle !== "function") {
        throw new Error("FileSystemFileHandle.createSyncAccessHandle is not supported in this browser");
    }
    const syncHandle = await fileHandle.createSyncAccessHandle();
    if (dirHandle === rootDirHandle) {
        openHandles.set(filename, syncHandle);
    }
    return syncHandle;
}

async function closeSyncHandleIfOpen(filename) {
    const existing = openHandles.get(filename);
    if (existing) {
        openHandles.delete(filename);
        try {
            existing.flush();
        } catch (_) {
            // Best-effort flush before close.
        }
        existing.close();
    }
}

async function readExistingSyncFile(dirHandle, filename) {
    let fileHandle;
    try {
        fileHandle = await dirHandle.getFileHandle(filename, { create: false });
    } catch (err) {
        if (err && err.name === "NotFoundError") {
            return null;
        }
        throw err;
    }
    if (typeof fileHandle.createSyncAccessHandle !== "function") {
        throw new Error("FileSystemFileHandle.createSyncAccessHandle is unavailable");
    }
    const syncHandle = await fileHandle.createSyncAccessHandle();
    try {
        const size = syncHandle.getSize();
        const buf = new Uint8Array(size);
        if (size > 0) {
            let readOffset = 0;
            while (readOffset < size) {
                const n = syncHandle.read(buf.subarray(readOffset), { at: readOffset });
                if (n <= 0) break;
                readOffset += n;
            }
        }
        if (dirHandle === rootDirHandle) {
            openHandles.set(filename, syncHandle);
        } else {
            syncHandle.close();
        }
        return buf.buffer;
    } catch (err) {
        syncHandle.close();
        throw err;
    }
}

async function resolveNestedDir(baseDir, segments, create) {
    let cur = baseDir;
    for (const seg of segments) {
        if (!seg || seg === ".") continue;
        if (seg === "..") throw new Error("Parent path traversal forbidden");
        cur = await cur.getDirectoryHandle(seg, { create });
    }
    return cur;
}

async function collectConfigFilesRecursive(dirHandle, prefix, out, transferList) {
    if (typeof dirHandle.entries !== "function") {
        return;
    }
    for await (const [name, handle] of dirHandle.entries()) {
        if (name.includes(".tmp.")) {
            // Clean up any stale atomic-write staging file from an interrupted session.
            try {
                await dirHandle.removeEntry(name);
            } catch (_) {}
            continue;
        }
        const relPath = prefix ? `${prefix}/${name}` : name;
        if (handle.kind === "directory") {
            await collectConfigFilesRecursive(handle, relPath, out, transferList);
        } else if (handle.kind === "file") {
            const sync = await handle.createSyncAccessHandle();
            try {
                const size = sync.getSize();
                const bytes = new Uint8Array(size);
                if (size > 0) {
                    sync.read(bytes, { at: 0 });
                }
                out.push({ path: relPath, bytes: bytes.buffer });
                transferList.push(bytes.buffer);
            } finally {
                sync.close();
            }
        }
    }
}

async function handleHydrate(msg) {
    if (!self.navigator || !self.navigator.storage || typeof self.navigator.storage.getDirectory !== "function") {
        throw new Error("navigator.storage.getDirectory() is unavailable");
    }
    for (const [name] of Array.from(openHandles.entries())) {
        await closeSyncHandleIfOpen(name);
    }

    const opfsRoot = await self.navigator.storage.getDirectory();
    const rootName = msg.rootDir || "daat-locus-v1";
    rootDirHandle = await opfsRoot.getDirectoryHandle(rootName, { create: true });
    configDirHandle = await rootDirHandle.getDirectoryHandle("config", { create: true });
    workspacesDirHandle = await rootDirHandle.getDirectoryHandle("workspaces", { create: true });
    // Ensure `/root` persistent home directory for `v86` Linux guest exists too.
    await rootDirHandle.getDirectoryHandle("linux-home", { create: true });

    // Probe `createSyncAccessHandle` capability early (catches Safari private mode).
    const probeHandle = await rootDirHandle.getFileHandle(".opfs-probe", { create: true });
    if (typeof probeHandle.createSyncAccessHandle !== "function") {
        throw new Error("createSyncAccessHandle is unsupported in this context");
    }
    const probeSync = await probeHandle.createSyncAccessHandle();
    probeSync.close();
    try {
        await rootDirHandle.removeEntry(".opfs-probe");
    } catch (_) {}

    const transferList = [];
    const dbBytes = await readExistingSyncFile(rootDirHandle, "dl.sqlite");
    if (dbBytes) transferList.push(dbBytes);

    const journalBytes = await readExistingSyncFile(rootDirHandle, "dl.sqlite-journal");
    if (journalBytes) transferList.push(journalBytes);

    const configFiles = [];
    await collectConfigFilesRecursive(configDirHandle, "", configFiles, transferList);

    const workspaces = [];
    if (typeof workspacesDirHandle.entries === "function") {
        for await (const [name, handle] of workspacesDirHandle.entries()) {
            if (handle.kind === "directory") {
                workspaces.push(name);
            }
        }
    }

    let usage = null;
    let quota = null;
    if (typeof self.navigator.storage.estimate === "function") {
        try {
            const est = await self.navigator.storage.estimate();
            if (typeof est.usage === "number") usage = est.usage;
            if (typeof est.quota === "number") quota = est.quota;
        } catch (_) {}
    }

    self.postMessage(
        {
            type: "hydrated",
            id: msg.id,
            ok: true,
            dbBytes,
            journalBytes,
            configFiles,
            workspaces,
            usage,
            quota,
        },
        transferList
    );
}

async function handleSqliteWrite(msg) {
    const syncHandle = await getOrOpenSyncHandle(rootDirHandle, msg.file, true);
    const chunk = msg.data instanceof Uint8Array ? msg.data : new Uint8Array(msg.data);
    let written = 0;
    while (written < chunk.byteLength) {
        const n = syncHandle.write(chunk.subarray(written), { at: msg.offset + written });
        if (n <= 0) {
            throw new Error(`Short SyncAccessHandle write on ${msg.file}`);
        }
        written += n;
    }
}

async function handleSqliteTruncate(msg) {
    const syncHandle = await getOrOpenSyncHandle(rootDirHandle, msg.file, true);
    syncHandle.truncate(msg.size);
}

async function handleSqliteSync(msg) {
    const syncHandle = openHandles.get(msg.file);
    if (syncHandle) {
        syncHandle.flush();
    }
    self.postMessage({ type: "ack", seq: msg.seq });
}

async function handleSqliteDelete(msg) {
    await closeSyncHandleIfOpen(msg.file);
    try {
        await rootDirHandle.removeEntry(msg.file);
    } catch (err) {
        if (!err || err.name !== "NotFoundError") {
            throw err;
        }
    }
    self.postMessage({ type: "ack", seq: msg.seq });
}

async function handleConfigWriteAtomic(msg) {
    const parts = String(msg.path).split("/").filter(Boolean);
    if (parts.length === 0) throw new Error("Empty config path");
    const leaf = parts.pop();
    const parentDir = await resolveNestedDir(configDirHandle, parts, true);
    const tmpName = `${leaf}.tmp.${msg.seq}`;
    const bytes = msg.data instanceof Uint8Array ? msg.data : new Uint8Array(msg.data);

    // Stage into `.tmp.<seq>` and flush before touching target (`AtomicReplacement`).
    const tmpFile = await parentDir.getFileHandle(tmpName, { create: true });
    const tmpSync = await tmpFile.createSyncAccessHandle();
    try {
        tmpSync.truncate(0);
        if (bytes.byteLength > 0) {
            tmpSync.write(bytes, { at: 0 });
        }
        tmpSync.flush();
    } finally {
        tmpSync.close();
    }

    const targetFile = await parentDir.getFileHandle(leaf, { create: true });
    const targetSync = await targetFile.createSyncAccessHandle();
    try {
        targetSync.truncate(0);
        if (bytes.byteLength > 0) {
            targetSync.write(bytes, { at: 0 });
        }
        targetSync.flush();
    } finally {
        targetSync.close();
    }

    try {
        await parentDir.removeEntry(tmpName);
    } catch (_) {}
    self.postMessage({ type: "ack", seq: msg.seq });
}

async function handleConfigDelete(msg) {
    const parts = String(msg.path).split("/").filter(Boolean);
    if (parts.length === 0) return;
    const leaf = parts.pop();
    try {
        const parentDir = await resolveNestedDir(configDirHandle, parts, false);
        await parentDir.removeEntry(leaf);
    } catch (err) {
        if (!err || err.name !== "NotFoundError") {
            throw err;
        }
    }
    self.postMessage({ type: "ack", seq: msg.seq });
}

async function handleWorkspaceCreateExclusive(msg) {
    const name = String(msg.name);
    try {
        await workspacesDirHandle.getDirectoryHandle(name, { create: false });
        // Directory already exists: refuse adoption (`DL.Terminal.assignWorkspace`).
        self.postMessage({
            type: "workspace_created",
            id: msg.id,
            created: false,
            collision: true,
        });
        return;
    } catch (err) {
        if (!err || err.name !== "NotFoundError") {
            throw err;
        }
    }
    await workspacesDirHandle.getDirectoryHandle(name, { create: true });
    self.postMessage({
        type: "workspace_created",
        id: msg.id,
        created: true,
        collision: false,
    });
}

async function handleWorkspaceRemove(msg) {
    try {
        await workspacesDirHandle.removeEntry(String(msg.name), { recursive: true });
    } catch (err) {
        if (!err || err.name !== "NotFoundError") {
            throw err;
        }
    }
}

async function handleBarrier(msg) {
    for (const [, syncHandle] of openHandles.entries()) {
        syncHandle.flush();
    }
    self.postMessage({ type: "barrier_done", id: msg.id, ok: true });
}

self.onmessage = (event) => {
    const msg = event.data;
    if (!msg || typeof msg.op !== "string") return;

    opQueue = opQueue.then(async () => {
        try {
            switch (msg.op) {
                case "hydrate":
                    await handleHydrate(msg);
                    break;
                case "write":
                    await handleSqliteWrite(msg);
                    break;
                case "truncate":
                    await handleSqliteTruncate(msg);
                    break;
                case "sync":
                    await handleSqliteSync(msg);
                    break;
                case "delete":
                    await handleSqliteDelete(msg);
                    break;
                case "config_write_atomic":
                    await handleConfigWriteAtomic(msg);
                    break;
                case "config_delete":
                    await handleConfigDelete(msg);
                    break;
                case "workspace_create_exclusive":
                    await handleWorkspaceCreateExclusive(msg);
                    break;
                case "workspace_remove":
                    await handleWorkspaceRemove(msg);
                    break;
                case "barrier":
                    await handleBarrier(msg);
                    break;
                default:
                    break;
            }
        } catch (err) {
            const classified = classifyOpfsError(err);
            if (msg.op === "hydrate") {
                self.postMessage({
                    type: "hydrated",
                    id: msg.id,
                    ok: false,
                    error: classified.message,
                });
            } else if (msg.op === "barrier") {
                self.postMessage({
                    type: "barrier_done",
                    id: msg.id,
                    ok: false,
                    sqliteCode: classified.sqliteCode,
                    error: classified.message,
                });
            } else if (msg.op === "workspace_create_exclusive") {
                self.postMessage({
                    type: "workspace_created",
                    id: msg.id,
                    created: false,
                    error: classified.message,
                });
            } else {
                self.postMessage({
                    type: "io_error",
                    seq: msg.seq || 0,
                    sqliteCode: classified.sqliteCode,
                    message: classified.message,
                });
            }
        }
    });
};

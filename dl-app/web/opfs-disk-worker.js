// Dedicated OPFS Chunked Sparse Block Storage Worker for DaatLocus Web.
//
// Manages two sparse virtual disks backed by OPFS `FileSystemSyncAccessHandle`:
//   - Disk 0 (`disks/ssd-v1/`):  32 GiB persistent `ext4` rootfs + workspace
//   - Disk 1 (`disks/swap-v1/`):  2 GiB ephemeral swap (cleared on every cold boot)
//
// Each disk is partitioned into 2 MiB chunk files (`c_XXXXXXXX.bin`). Unallocated
// chunks are absent from OPFS and marked `0` in the shared allocated-chunk bitset
// inside the `SharedArrayBuffer` so guest reads of holes return zeros immediately
// without touching OPFS. `OP_TRIM` (triggered by guest `FITRIM` via the trailing
// 4 KiB doorbell sector or explicit manual reclaim) closes and deletes freed 2 MiB
// chunk files via `removeEntry()` and clears their bitset bits.

"use strict";

const MAGIC_SEED = "DLSD0001";
const SSD_SCHEMA_VERSION = 2;
const CHUNK_BYTES = 2 * 1024 * 1024; // 2 MiB
const CHUNK_SHIFT = 21;
const CHUNK_MASK = CHUNK_BYTES - 1;
const MAX_OPEN_HANDLES = 64;

const SSD_CAPACITY_BYTES = 32 * 1024 * 1024 * 1024; // 32 GiB
const SWAP_CAPACITY_BYTES = 2 * 1024 * 1024 * 1024; // 2 GiB
const SSD_NUM_CHUNKS = SSD_CAPACITY_BYTES / CHUNK_BYTES; // 16384
const SWAP_NUM_CHUNKS = SWAP_CAPACITY_BYTES / CHUNK_BYTES; // 1024

// SharedArrayBuffer layout (must match `dl-vm-worker.js`).
const CTRL_BYTES = 1024;
const DATA_BYTES = 4 * 1024 * 1024; // 4 MiB transfer window
const SSD_BITSET_BYTES = SSD_NUM_CHUNKS / 8; // 2048 bytes
const SWAP_BITSET_BYTES = SWAP_NUM_CHUNKS / 8; // 128 bytes
const DATA_OFFSET = CTRL_BYTES;
const SSD_BITSET_OFFSET = DATA_OFFSET + DATA_BYTES;
const SWAP_BITSET_OFFSET = SSD_BITSET_OFFSET + SSD_BITSET_BYTES;

const CTRL_SEQ = 0;
const CTRL_STATE = 1;
const CTRL_OP = 2;
const CTRL_DISK = 3;
const CTRL_OFF_LO = 4;
const CTRL_OFF_HI = 5;
const CTRL_LEN_LO = 6;
const CTRL_LEN_HI = 7;
const CTRL_RET_LO = 8;
const CTRL_RET_HI = 9;
const CTRL_ERR = 10;
const CTRL_SSD_ALLOC_CHUNKS = 11;
const CTRL_SWAP_ALLOC_CHUNKS = 12;
const CTRL_WRITTEN_SINCE_TRIM_MB = 13;
const CTRL_TOTAL_TRIM_RECLAIMED_LO = 14;
const CTRL_TOTAL_TRIM_RECLAIMED_HI = 15;
const CTRL_TOTAL_FLUSHED_LO = 16;
const CTRL_TOTAL_FLUSHED_HI = 17;

const STATE_IDLE = 0;
const STATE_PENDING = 1;
const STATE_DONE = 2;
const STATE_ERROR = 3;

const OP_READ = 1;
const OP_WRITE = 2;
const OP_FLUSH = 3;
const OP_TRIM = 4;
const OP_STATS = 5;
const OP_TRIM_COMPLETE = 6;

const ERR_NONE = 0;
const ERR_IO = 5;      // EIO
const ERR_NOSPC = 28;  // ENOSPC
const ERR_INVAL = 22;  // EINVAL

/** @type {Int32Array | null} */
let ctrl = null;
/** @type {Uint8Array | null} */
let dataView = null;
/** @type {Uint8Array | null} */
let sabBytes = null;
/** @type {Int32Array | null} */
let ssdBitsetI32 = null;
/** @type {Int32Array | null} */
let swapBitsetI32 = null;

/** @type {FileSystemDirectoryHandle | null} */
let ssdDir = null;
/** @type {FileSystemDirectoryHandle | null} */
let swapDir = null;

const ssdAlloc = new Uint8Array(SSD_NUM_CHUNKS);
const swapAlloc = new Uint8Array(SWAP_NUM_CHUNKS);

let ssdAllocCount = 0;
let swapAllocCount = 0;
let ssdWrittenSinceTrimBytes = 0;
let totalTrimReclaimedBytes = 0;
let totalFlushedBytes = 0;
let pendingDirtyBytes = 0;

const zeroChunkScratch = new Uint8Array(CHUNK_BYTES);
const verifyChunkScratch = new Uint8Array(CHUNK_BYTES);
const verifyChunkU32 = new Uint32Array(verifyChunkScratch.buffer);

/**
 * LRU map of open `FileSystemSyncAccessHandle`s.
 * Key: `${diskId}:${chunkIdx}`, Value: `{ diskId, chunkIdx, handle, dirty }`.
 */
const handleCache = new Map();

function chunkFilename(chunkIdx) {
    return `c_${chunkIdx.toString(16).padStart(8, "0")}.bin`;
}

function readU64FromCtrl(loIdx, hiIdx) {
    const lo = Atomics.load(ctrl, loIdx) >>> 0;
    const hi = Atomics.load(ctrl, hiIdx) >>> 0;
    return hi * 4294967296 + lo;
}

function writeU64ToCtrl(loIdx, hiIdx, value) {
    const v = Math.max(0, Math.floor(value));
    const lo = v >>> 0;
    const hi = Math.floor(v / 4294967296) >>> 0;
    Atomics.store(ctrl, loIdx, lo);
    Atomics.store(ctrl, hiIdx, hi);
}

function getDiskState(diskId) {
    if (diskId === 0) {
        return {
            dir: ssdDir,
            capacity: SSD_CAPACITY_BYTES,
            numChunks: SSD_NUM_CHUNKS,
            alloc: ssdAlloc,
            bitset: ssdBitsetI32,
            isSsd: true,
        };
    }
    return {
        dir: swapDir,
        capacity: SWAP_CAPACITY_BYTES,
        numChunks: SWAP_NUM_CHUNKS,
        alloc: swapAlloc,
        bitset: swapBitsetI32,
        isSsd: false,
    };
}

function setChunkAllocated(diskId, chunkIdx, allocated) {
    const ds = getDiskState(diskId);
    const prev = ds.alloc[chunkIdx] === 1;
    if (prev === allocated) return;
    ds.alloc[chunkIdx] = allocated ? 1 : 0;
    if (diskId === 0) {
        ssdAllocCount += allocated ? 1 : -1;
    } else {
        swapAllocCount += allocated ? 1 : -1;
    }
    const wordIdx = chunkIdx >>> 5;
    const bitMask = 1 << (chunkIdx & 31);
    if (ds.bitset) {
        if (allocated) {
            Atomics.or(ds.bitset, wordIdx, bitMask);
        } else {
            Atomics.and(ds.bitset, wordIdx, ~bitMask);
        }
    }
}

function publishCounters() {
    if (!ctrl) return;
    Atomics.store(ctrl, CTRL_SSD_ALLOC_CHUNKS, ssdAllocCount | 0);
    Atomics.store(ctrl, CTRL_SWAP_ALLOC_CHUNKS, swapAllocCount | 0);
    Atomics.store(
        ctrl,
        CTRL_WRITTEN_SINCE_TRIM_MB,
        Math.floor(ssdWrittenSinceTrimBytes / (1024 * 1024)) | 0
    );
    writeU64ToCtrl(
        CTRL_TOTAL_TRIM_RECLAIMED_LO,
        CTRL_TOTAL_TRIM_RECLAIMED_HI,
        totalTrimReclaimedBytes
    );
    writeU64ToCtrl(CTRL_TOTAL_FLUSHED_LO, CTRL_TOTAL_FLUSHED_HI, totalFlushedBytes);
}

function isRangeAllZero(bytes, offset, length) {
    const end = offset + length;
    let i = offset;
    // Align to 4 bytes if possible for fast Uint32 scan.
    const alignedStart = Math.min(end, (i + 3) & ~3);
    while (i < alignedStart) {
        if (bytes[i++] !== 0) return false;
    }
    const alignedEnd = end & ~3;
    if (alignedEnd > i && (bytes.byteOffset + i) % 4 === 0) {
        const u32 = new Uint32Array(bytes.buffer, bytes.byteOffset + i, (alignedEnd - i) >>> 2);
        for (let j = 0; j < u32.length; j++) {
            if (u32[j] !== 0) return false;
        }
        i = alignedEnd;
    }
    while (i < end) {
        if (bytes[i++] !== 0) return false;
    }
    return true;
}

function isHandleAllZero(handle) {
    let off = 0;
    while (off < CHUNK_BYTES) {
        const n = handle.read(verifyChunkScratch.subarray(off), { at: off });
        if (n <= 0) break;
        off += n;
    }
    if (off < CHUNK_BYTES) {
        verifyChunkScratch.fill(0, off);
    }
    for (let i = 0; i < verifyChunkU32.length; i++) {
        if (verifyChunkU32[i] !== 0) return false;
    }
    return true;
}

function touchHandle(key, entry) {
    handleCache.delete(key);
    handleCache.set(key, entry);
}

function closeCachedHandle(key) {
    const entry = handleCache.get(key);
    if (!entry) return;
    handleCache.delete(key);
    try {
        if (entry.dirty) {
            entry.handle.flush();
        }
    } catch (_) {}
    try {
        entry.handle.close();
    } catch (_) {}
}

function evictIfNeeded() {
    while (handleCache.size >= MAX_OPEN_HANDLES) {
        const oldestKey = handleCache.keys().next().value;
        if (oldestKey === undefined) break;
        closeCachedHandle(oldestKey);
    }
}

async function openChunkHandle(diskId, chunkIdx, create) {
    const key = `${diskId}:${chunkIdx}`;
    const cached = handleCache.get(key);
    if (cached) {
        touchHandle(key, cached);
        return cached;
    }
    const ds = getDiskState(diskId);
    if (!ds.dir) {
        throw new Error("OPFS disk directory is not initialized");
    }
    evictIfNeeded();
    const fh = await ds.dir.getFileHandle(chunkFilename(chunkIdx), { create });
    const handle = await fh.createSyncAccessHandle();
    const size = handle.getSize();
    if (create && size < CHUNK_BYTES) {
        handle.truncate(CHUNK_BYTES);
    }
    const entry = { diskId, chunkIdx, handle, dirty: false };
    handleCache.set(key, entry);
    if (create) {
        setChunkAllocated(diskId, chunkIdx, true);
    }
    return entry;
}

async function deleteChunk(diskId, chunkIdx) {
    const key = `${diskId}:${chunkIdx}`;
    closeCachedHandle(key);
    const ds = getDiskState(diskId);
    if (!ds.dir) return false;
    try {
        await ds.dir.removeEntry(chunkFilename(chunkIdx));
    } catch (err) {
        if (!err || err.name !== "NotFoundError") {
            throw err;
        }
    }
    const wasAlloc = ds.alloc[chunkIdx] === 1;
    setChunkAllocated(diskId, chunkIdx, false);
    return wasAlloc;
}

async function clearDirectoryEntries(dirHandle) {
    if (!dirHandle || typeof dirHandle.entries !== "function") return;
    const names = [];
    for await (const [name] of dirHandle.entries()) {
        names.push(name);
    }
    for (const name of names) {
        try {
            await dirHandle.removeEntry(name, { recursive: true });
        } catch (_) {}
    }
}

async function scanAllocatedChunks(diskId) {
    const ds = getDiskState(diskId);
    ds.alloc.fill(0);
    if (ds.bitset) ds.bitset.fill(0);
    if (diskId === 0) ssdAllocCount = 0;
    else swapAllocCount = 0;

    if (!ds.dir || typeof ds.dir.entries !== "function") return;
    for await (const [name, handle] of ds.dir.entries()) {
        if (handle.kind !== "file") continue;
        const m = /^c_([0-9a-fA-F]{8})\.bin$/.exec(name);
        if (!m) continue;
        const idx = parseInt(m[1], 16);
        if (idx >= 0 && idx < ds.numChunks) {
            setChunkAllocated(diskId, idx, true);
        }
    }
}

function readAllSync(handle, dst, atOffset) {
    let done = 0;
    while (done < dst.byteLength) {
        const n = handle.read(dst.subarray(done), { at: atOffset + done });
        if (n <= 0) {
            dst.fill(0, done);
            break;
        }
        done += n;
    }
}

function writeAllSync(handle, src, atOffset) {
    let done = 0;
    while (done < src.byteLength) {
        const n = handle.write(src.subarray(done), { at: atOffset + done });
        if (n <= 0) {
            throw new Error("Short OPFS SyncAccessHandle write");
        }
        done += n;
    }
}

async function applySsdSeed(seedBytes) {
    if (!seedBytes || seedBytes.byteLength < 24) {
        throw new Error("Invalid SSD seed image");
    }
    const magic = String.fromCharCode(
        seedBytes[0], seedBytes[1], seedBytes[2], seedBytes[3],
        seedBytes[4], seedBytes[5], seedBytes[6], seedBytes[7]
    );
    if (magic !== MAGIC_SEED) {
        throw new Error(`Unexpected SSD seed magic: ${magic}`);
    }
    const dv = new DataView(seedBytes.buffer, seedBytes.byteOffset, seedBytes.byteLength);
    const extentCount = dv.getUint32(20, true);
    let pos = 24;
    for (let i = 0; i < extentCount; i++) {
        if (pos + 12 > seedBytes.byteLength) {
            throw new Error("Truncated SSD seed extent header");
        }
        const offLo = dv.getUint32(pos, true);
        const offHi = dv.getUint32(pos + 4, true);
        const len = dv.getUint32(pos + 8, true);
        pos += 12;
        if (pos + len > seedBytes.byteLength) {
            throw new Error("Truncated SSD seed extent payload");
        }
        let absOff = offHi * 4294967296 + offLo;
        let srcOff = pos;
        let rem = len;
        while (rem > 0) {
            const chunkIdx = Math.floor(absOff / CHUNK_BYTES);
            const inChunk = absOff - chunkIdx * CHUNK_BYTES;
            const take = Math.min(rem, CHUNK_BYTES - inChunk);
            const entry = await openChunkHandle(0, chunkIdx, true);
            writeAllSync(entry.handle, seedBytes.subarray(srcOff, srcOff + take), inChunk);
            entry.dirty = true;
            absOff += take;
            srcOff += take;
            rem -= take;
        }
        pos += len;
    }
    for (const entry of handleCache.values()) {
        if (entry.diskId === 0 && entry.dirty) {
            entry.handle.flush();
            entry.dirty = false;
        }
    }
}

async function readMetaJson(dirHandle) {
    try {
        const fh = await dirHandle.getFileHandle("meta.json", { create: false });
        const file = await fh.getFile();
        return JSON.parse(await file.text());
    } catch (_) {
        return null;
    }
}

async function writeMetaJson(dirHandle, obj) {
    const fh = await dirHandle.getFileHandle("meta.json", { create: true });
    const sh = await fh.createSyncAccessHandle();
    try {
        const encoded = new TextEncoder().encode(JSON.stringify(obj));
        sh.truncate(0);
        sh.write(encoded, { at: 0 });
        sh.flush();
    } finally {
        sh.close();
    }
}

async function readLegacyTree(dirHandle, prefix = "") {
    const out = [];
    if (!dirHandle || typeof dirHandle.entries !== "function") return out;
    for await (const [name, handle] of dirHandle.entries()) {
        if (!name || name === "." || name === "..") continue;
        const rel = prefix ? `${prefix}/${name}` : name;
        if (handle.kind === "directory") {
            out.push({ kind: "dir", rel });
            out.push(...(await readLegacyTree(handle, rel)));
        } else if (handle.kind === "file") {
            try {
                const file = await handle.getFile();
                if (file.size <= 32 * 1024 * 1024) {
                    out.push({ kind: "file", rel, size: file.size });
                }
            } catch (_) {}
        }
    }
    return out;
}

async function handleReadOp(diskId, offset, len) {
    const ds = getDiskState(diskId);
    const maxLen = Math.min(len, DATA_BYTES);
    let done = 0;
    while (done < maxLen) {
        const abs = offset + done;
        if (abs >= ds.capacity) {
            dataView.fill(0, done, maxLen);
            break;
        }
        const chunkIdx = Math.floor(abs / CHUNK_BYTES);
        const inChunk = abs - chunkIdx * CHUNK_BYTES;
        const take = Math.min(maxLen - done, CHUNK_BYTES - inChunk);
        if (chunkIdx >= ds.numChunks || ds.alloc[chunkIdx] === 0) {
            dataView.fill(0, done, done + take);
        } else {
            try {
                const entry = await openChunkHandle(diskId, chunkIdx, false);
                readAllSync(entry.handle, dataView.subarray(done, done + take), inChunk);
            } catch (err) {
                if (err && err.name === "NotFoundError") {
                    setChunkAllocated(diskId, chunkIdx, false);
                    dataView.fill(0, done, done + take);
                } else {
                    throw err;
                }
            }
        }
        done += take;
    }
    return maxLen;
}

async function handleWriteOp(diskId, offset, len) {
    const ds = getDiskState(diskId);
    const maxLen = Math.min(len, DATA_BYTES);
    let done = 0;
    while (done < maxLen) {
        const abs = offset + done;
        if (abs >= ds.capacity) {
            break;
        }
        const chunkIdx = Math.floor(abs / CHUNK_BYTES);
        if (chunkIdx >= ds.numChunks) {
            break;
        }
        const inChunk = abs - chunkIdx * CHUNK_BYTES;
        const take = Math.min(maxLen - done, CHUNK_BYTES - inChunk);
        if (ds.alloc[chunkIdx] === 0 && isRangeAllZero(dataView, done, take)) {
            done += take;
            continue;
        }
        const entry = await openChunkHandle(diskId, chunkIdx, true);
        writeAllSync(entry.handle, dataView.subarray(done, done + take), inChunk);
        entry.dirty = true;
        if (diskId === 0) {
            ssdWrittenSinceTrimBytes += take;
            pendingDirtyBytes += take;
        }
        done += take;
    }
    return done;
}

async function handleFlushOp(diskId) {
    let flushedDirty = false;
    for (const entry of handleCache.values()) {
        if (entry.diskId === diskId && entry.dirty) {
            entry.handle.flush();
            entry.dirty = false;
            flushedDirty = true;
        }
    }
    if (diskId === 0) {
        if (flushedDirty || pendingDirtyBytes > 0) {
            totalFlushedBytes += Math.max(pendingDirtyBytes, 1);
            pendingDirtyBytes = 0;
        }
    }
    return 0;
}

async function handleTrimOp(diskId, startByte, lenBytes) {
    const ds = getDiskState(diskId);
    if (lenBytes <= 0 || startByte >= ds.capacity) {
        return 0;
    }
    const clampedStart = Math.max(0, startByte);
    const clampedEnd = Math.min(ds.capacity, clampedStart + lenBytes);
    if (clampedEnd <= clampedStart) return 0;

    const firstChunk = Math.floor(clampedStart / CHUNK_BYTES);
    const lastChunk = Math.floor((clampedEnd - 1) / CHUNK_BYTES);
    let reclaimed = 0;

    for (let c = firstChunk; c <= lastChunk; c++) {
        if (c < 0 || c >= ds.numChunks) continue;
        if (ds.alloc[c] === 0) continue;
        const cStart = c * CHUNK_BYTES;
        const cEnd = cStart + CHUNK_BYTES;
        if (clampedStart <= cStart && clampedEnd >= cEnd) {
            // Fully covered 2 MiB chunk: delete OPFS chunk file outright.
            if (await deleteChunk(diskId, c)) {
                reclaimed += CHUNK_BYTES;
            }
        } else {
            // Partially covered boundary chunk: zero covered range, drop if entire chunk is zero.
            const zStart = Math.max(0, clampedStart - cStart);
            const zEnd = Math.min(CHUNK_BYTES, clampedEnd - cStart);
            if (zEnd > zStart) {
                try {
                    const entry = await openChunkHandle(diskId, c, false);
                    writeAllSync(entry.handle, zeroChunkScratch.subarray(0, zEnd - zStart), zStart);
                    entry.dirty = true;
                    if (isHandleAllZero(entry.handle)) {
                        if (await deleteChunk(diskId, c)) {
                            reclaimed += CHUNK_BYTES;
                        }
                    } else {
                        entry.handle.flush();
                        entry.dirty = false;
                    }
                } catch (err) {
                    if (err && err.name === "NotFoundError") {
                        setChunkAllocated(diskId, c, false);
                    } else {
                        throw err;
                    }
                }
            }
        }
    }

    if (diskId === 0) {
        totalTrimReclaimedBytes += reclaimed;
    }
    return reclaimed;
}

function classifyErr(err) {
    const name = err && err.name ? String(err.name) : "";
    const msg = err && err.message ? String(err.message) : String(err);
    if (name === "QuotaExceededError" || /quota/i.test(msg)) {
        return ERR_NOSPC;
    }
    return ERR_IO;
}

let loopRunning = false;
let lastHandledSeq = 0;

async function processPendingCommand() {
    if (!ctrl) return;
    const state = Atomics.load(ctrl, CTRL_STATE);
    if (state !== STATE_PENDING) return;

    const op = Atomics.load(ctrl, CTRL_OP);
    const diskId = Atomics.load(ctrl, CTRL_DISK);
    const offset = readU64FromCtrl(CTRL_OFF_LO, CTRL_OFF_HI);
    const len = readU64FromCtrl(CTRL_LEN_LO, CTRL_LEN_HI);

    let errCode = ERR_NONE;
    let ret = 0;
    try {
        switch (op) {
            case OP_READ:
                ret = await handleReadOp(diskId, offset, len);
                break;
            case OP_WRITE:
                ret = await handleWriteOp(diskId, offset, len);
                break;
            case OP_FLUSH:
                ret = await handleFlushOp(diskId);
                break;
            case OP_TRIM:
                ret = await handleTrimOp(diskId, offset, len);
                break;
            case OP_STATS:
                ret = 0;
                break;
            case OP_TRIM_COMPLETE:
                await handleFlushOp(0);
                ssdWrittenSinceTrimBytes = 0;
                ret = totalTrimReclaimedBytes;
                break;
            default:
                errCode = ERR_INVAL;
                break;
        }
    } catch (err) {
        errCode = classifyErr(err);
        console.warn("[opfs-disk-worker] op failed:", op, err);
    }

    publishCounters();
    Atomics.store(ctrl, CTRL_ERR, errCode);
    writeU64ToCtrl(CTRL_RET_LO, CTRL_RET_HI, ret);
    Atomics.store(ctrl, CTRL_STATE, errCode === ERR_NONE ? STATE_DONE : STATE_ERROR);
    Atomics.notify(ctrl, CTRL_STATE, 1);
}

async function runSabLoop() {
    if (loopRunning || !ctrl) return;
    loopRunning = true;
    while (ctrl) {
        await processPendingCommand();
        const curSeq = Atomics.load(ctrl, CTRL_SEQ);
        if (curSeq !== lastHandledSeq) {
            lastHandledSeq = curSeq;
            continue;
        }
        if (typeof Atomics.waitAsync === "function") {
            const res = Atomics.waitAsync(ctrl, CTRL_SEQ, curSeq);
            if (res.async) {
                await res.value;
            }
            lastHandledSeq = Atomics.load(ctrl, CTRL_SEQ);
        } else {
            // Fallback for runtimes without Atomics.waitAsync: wait for postMessage("wake").
            await new Promise((resolve) => {
                wakeResolver = resolve;
            });
            wakeResolver = null;
            lastHandledSeq = Atomics.load(ctrl, CTRL_SEQ);
        }
    }
    loopRunning = false;
}

let wakeResolver = null;

async function hasAnyLegacyEntry(dirHandle) {
    if (!dirHandle || typeof dirHandle.entries !== "function") return false;
    for await (const [name, handle] of dirHandle.entries()) {
        if (!name || name === "." || name === "..") continue;
        if (handle.kind === "file") {
            try {
                const file = await handle.getFile();
                if (file.size <= 32 * 1024 * 1024) return true;
            } catch (_) {}
        } else if (handle.kind === "directory") {
            if (await hasAnyLegacyEntry(handle)) return true;
        }
    }
    return false;
}

self.onmessage = async (event) => {
    const msg = event.data;
    if (!msg || typeof msg.op !== "string") return;

    if (msg.op === "wake") {
        if (wakeResolver) {
            const r = wakeResolver;
            wakeResolver = null;
            r();
        }
        return;
    }

    if (msg.op === "needs_seed") {
        try {
            const storageRoot = await self.navigator.storage.getDirectory();
            const rootDir = await storageRoot.getDirectoryHandle(msg.opfsRootDir || "daat-locus-v1", { create: true });
            const disksDir = await rootDir.getDirectoryHandle("disks", { create: true });
            const candidateSsd = await disksDir.getDirectoryHandle("ssd-v1", { create: true });
            const meta = await readMetaJson(candidateSsd);
            const isValidExisting = Boolean(
                meta &&
                meta.version === SSD_SCHEMA_VERSION &&
                meta.capacityBytes === SSD_CAPACITY_BYTES &&
                meta.verified === true
            );
            const needsSeed = Boolean(msg.forceReseed) || !isValidExisting;
            const shouldCheckLegacy = needsSeed || !(meta && meta.legacyMigrated === true);
            let hasLegacyData = false;
            if (shouldCheckLegacy) {
                try {
                    const lh = await rootDir.getDirectoryHandle("linux-home", { create: false });
                    hasLegacyData = await hasAnyLegacyEntry(lh);
                } catch (_) {}
                if (!hasLegacyData) {
                    try {
                        const ws = await rootDir.getDirectoryHandle("workspaces", { create: false });
                        hasLegacyData = await hasAnyLegacyEntry(ws);
                    } catch (_) {}
                }
            }
            self.postMessage({
                type: "seed_check",
                needsSeed,
                hasLegacyData,
            });
        } catch (err) {
            self.postMessage({
                type: "seed_check",
                needsSeed: true,
                hasLegacyData: false,
                error: err && err.message ? err.message : String(err),
            });
        }
        return;
    }

    if (msg.op === "init") {
        try {
            const sab = msg.sab;
            ctrl = new Int32Array(sab, 0, CTRL_BYTES / 4);
            dataView = new Uint8Array(sab, DATA_OFFSET, DATA_BYTES);
            sabBytes = new Uint8Array(sab);
            ssdBitsetI32 = new Int32Array(sab, SSD_BITSET_OFFSET, SSD_BITSET_BYTES / 4);
            swapBitsetI32 = new Int32Array(sab, SWAP_BITSET_OFFSET, SWAP_BITSET_BYTES / 4);
            lastHandledSeq = Atomics.load(ctrl, CTRL_SEQ);

            const storageRoot = await self.navigator.storage.getDirectory();
            const rootDir = await storageRoot.getDirectoryHandle(msg.opfsRootDir || "daat-locus-v1", { create: true });
            const disksDir = await rootDir.getDirectoryHandle("disks", { create: true });
            ssdDir = await disksDir.getDirectoryHandle("ssd-v1", { create: true });
            swapDir = await disksDir.getDirectoryHandle("swap-v1", { create: true });

            // Always reset ephemeral swap disk on cold boot.
            await clearDirectoryEntries(swapDir);
            swapAlloc.fill(0);
            swapBitsetI32.fill(0);
            swapAllocCount = 0;

            const meta = await readMetaJson(ssdDir);
            const isValidExisting = Boolean(
                meta &&
                meta.version === SSD_SCHEMA_VERSION &&
                meta.capacityBytes === SSD_CAPACITY_BYTES &&
                meta.verified === true
            );
            if (msg.forceReseed || !isValidExisting) {
                if (!msg.ssdSeedBuffer) {
                    throw new Error("Missing SSD seed image for first-time initialization");
                }
                await clearDirectoryEntries(ssdDir);
                ssdAlloc.fill(0);
                ssdBitsetI32.fill(0);
                ssdAllocCount = 0;
                await applySsdSeed(new Uint8Array(msg.ssdSeedBuffer));
                await writeMetaJson(ssdDir, {
                    version: SSD_SCHEMA_VERSION,
                    capacityBytes: SSD_CAPACITY_BYTES,
                    chunkBytes: CHUNK_BYTES,
                    verified: false,
                    legacyMigrated: false,
                });
            } else {
                await scanAllocatedChunks(0);
            }

            // Initialize swap meta for observability.
            await writeMetaJson(swapDir, {
                version: 1,
                capacityBytes: SWAP_CAPACITY_BYTES,
                chunkBytes: CHUNK_BYTES,
            });

            publishCounters();
            self.postMessage({
                type: "ready",
                capacityBytes: SSD_CAPACITY_BYTES,
                allocatedBytes: ssdAllocCount * CHUNK_BYTES,
                swapCapacityBytes: SWAP_CAPACITY_BYTES,
                swapAllocatedBytes: swapAllocCount * CHUNK_BYTES,
                chunkBytes: CHUNK_BYTES,
                totalFlushedBytes,
            });
            void runSabLoop();
        } catch (err) {
            self.postMessage({
                type: "init_error",
                error: err && err.message ? err.message : String(err),
            });
        }
        return;
    }

    if (msg.op === "mark_verified") {
        try {
            if (ssdDir) {
                await writeMetaJson(ssdDir, {
                    version: SSD_SCHEMA_VERSION,
                    capacityBytes: SSD_CAPACITY_BYTES,
                    chunkBytes: CHUNK_BYTES,
                    verified: true,
                    legacyMigrated: true,
                });
            }
            self.postMessage({ type: "verified_ack", ok: true });
        } catch (err) {
            self.postMessage({
                type: "verified_ack",
                ok: false,
                error: err && err.message ? err.message : String(err),
            });
        }
        return;
    }

    if (msg.op === "stats") {
        publishCounters();
        self.postMessage({
            type: "stats",
            reqId: msg.reqId,
            capacityBytes: SSD_CAPACITY_BYTES,
            allocatedBytes: ssdAllocCount * CHUNK_BYTES,
            swapCapacityBytes: SWAP_CAPACITY_BYTES,
            swapAllocatedBytes: swapAllocCount * CHUNK_BYTES,
            chunkBytes: CHUNK_BYTES,
            writtenSinceTrimBytes: ssdWrittenSinceTrimBytes,
            totalTrimReclaimedBytes,
            totalFlushedBytes,
        });
        return;
    }
};

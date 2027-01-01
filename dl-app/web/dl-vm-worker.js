// 64-bit `qemu-system-x86_64.wasm` Coordinator for DaatLocus Web (`backend/src/terminal/wasm_linux.rs`).
//
// Runs inside the hidden same-origin `<iframe src="./dl-vm-host.html">` so Emscripten's
// `-sPROXY_TO_PTHREAD=1` runs QEMU `main()`, both vCPU threads (`-smp 2`), and I/O
// threads in child `em-pthread` Web Workers completely off the UI thread. Removing
// the iframe cleanly terminates every pthread worker and reclaims `SharedArrayBuffer`.
//
// Also embeds a BSD-2-Clause-inspired L2 Ethernet/ARP/IPv4/ICMP/Fake-IP-DNS/TCP NAT
// router bridging QEMU's `-netdev socket` (`virtio-net-pci`, `eth0`) to a stateless
// WISP v1 WebSocket relay (`wss://dl-gateway.shadow3.work/_dl_wisp`).

"use strict";

const globalScope = typeof window !== "undefined" ? window : self;

const MAGIC_0 = 0xD1;
const MAGIC_1 = 0x4C;
const HEADER_LEN = 11;
const MAX_FRAME_PAYLOAD = 65536;

const S_IFMT = 0xF000;
const S_IFDIR = 0x4000;
const S_IFREG = 0x8000;
const S_IFLNK = 0xA000;

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder("utf-8");

// ============================================================================
// Host Transport (`MessagePort` in hidden iframe or Dedicated Worker fallback)
// ============================================================================

let hostPort = null;

function postToHost(msg, transfer) {
    if (hostPort) {
        if (transfer && transfer.length > 0) {
            hostPort.postMessage(msg, transfer);
        } else {
            hostPort.postMessage(msg);
        }
    } else if (typeof self.postMessage === "function") {
        if (transfer && transfer.length > 0) {
            self.postMessage(msg, transfer);
        } else {
            self.postMessage(msg);
        }
    }
}

let currentBootEpoch = 0;
let bootGuestReadySeen = false;
let qemuInstance = null;
let qemuFS = null;
let activeConfig = null;
let networkBridge = null;

let opfsRootHandle = null;
let opfsWorkspacesRoot = null;
let opfsLinuxHome = null;
let activeWorkspaceName = null;
let activeWorkspaceHandle = null;
let suppressOpfsMirror = false;

/** Sequential queue for OPFS write-through mutations from `virtio-9p` (`MEMFS`). */
let opfsSyncQueue = Promise.resolve();
const unsyncedOpfsPaths = new Set();

/** @type {Map<string, { requestsOffset: number }>} */
const activeToolPorts = new Map();

// ============================================================================
// Chunked Sparse OPFS Virtual SSD / Swap Bridge (`opfs-disk-worker.js`)
// ============================================================================

const DISK_CHUNK_BYTES = 2 * 1024 * 1024;
const DISK_CHUNK_SHIFT = 21;
const SSD_CAPACITY_BYTES = 32 * 1024 * 1024 * 1024; // 32 GiB usable
const SWAP_CAPACITY_BYTES = 2 * 1024 * 1024 * 1024; // 2 GiB usable
const DISK_DOORBELL_BYTES = 4096;
const SSD_TOTAL_BYTES = SSD_CAPACITY_BYTES + DISK_DOORBELL_BYTES;
const SWAP_TOTAL_BYTES = SWAP_CAPACITY_BYTES + DISK_DOORBELL_BYTES;
const SSD_NUM_CHUNKS = SSD_CAPACITY_BYTES / DISK_CHUNK_BYTES;
const SWAP_NUM_CHUNKS = SWAP_CAPACITY_BYTES / DISK_CHUNK_BYTES;

const DISK_CTRL_BYTES = 1024;
const DISK_DATA_BYTES = 4 * 1024 * 1024;
const SSD_BITSET_BYTES = SSD_NUM_CHUNKS / 8;
const SWAP_BITSET_BYTES = SWAP_NUM_CHUNKS / 8;
const DISK_DATA_OFFSET = DISK_CTRL_BYTES;
const SSD_BITSET_OFFSET = DISK_DATA_OFFSET + DISK_DATA_BYTES;
const SWAP_BITSET_OFFSET = SSD_BITSET_OFFSET + SSD_BITSET_BYTES;
const DISK_SAB_BYTES = SWAP_BITSET_OFFSET + SWAP_BITSET_BYTES;

const DCTRL_SEQ = 0;
const DCTRL_STATE = 1;
const DCTRL_OP = 2;
const DCTRL_DISK = 3;
const DCTRL_OFF_LO = 4;
const DCTRL_OFF_HI = 5;
const DCTRL_LEN_LO = 6;
const DCTRL_LEN_HI = 7;
const DCTRL_RET_LO = 8;
const DCTRL_RET_HI = 9;
const DCTRL_ERR = 10;
const DCTRL_SSD_ALLOC_CHUNKS = 11;
const DCTRL_SWAP_ALLOC_CHUNKS = 12;
const DCTRL_WRITTEN_SINCE_TRIM_MB = 13;
const DCTRL_TOTAL_TRIM_RECLAIMED_LO = 14;
const DCTRL_TOTAL_TRIM_RECLAIMED_HI = 15;
const DCTRL_TOTAL_FLUSHED_LO = 16;
const DCTRL_TOTAL_FLUSHED_HI = 17;

const DSTATE_PENDING = 1;
const DSTATE_ERROR = 3;

const DOP_READ = 1;
const DOP_WRITE = 2;
const DOP_FLUSH = 3;
const DOP_TRIM = 4;
const DOP_STATS = 5;
const DOP_TRIM_COMPLETE = 6;

const TRIM_DOORBELL_MAGIC = [0x44, 0x4C, 0x54, 0x52, 0x49, 0x4D, 0x30, 0x31]; // "DLTRIM01"

let diskWorker = null;
let diskSab = null;
let diskCtrl = null;
let diskData = null;
let diskSsdBitset = null;
let diskSwapBitset = null;
let diskSeq = 0;
let diskWorkerNeedsWakeMsg = typeof Atomics.waitAsync !== "function";
let actualBootMemoryMiB = 2047;
let idleTrimTimer = null;

function readDiskU64(loIdx, hiIdx) {
    const lo = Atomics.load(diskCtrl, loIdx) >>> 0;
    const hi = Atomics.load(diskCtrl, hiIdx) >>> 0;
    return hi * 4294967296 + lo;
}

function diskSabCall(op, diskId, offset, length) {
    if (!diskCtrl) {
        throw new Error("OPFS disk worker is not initialized");
    }
    const offVal = Math.max(0, Math.floor(offset));
    const lenVal = Math.max(0, Math.floor(length));
    Atomics.store(diskCtrl, DCTRL_OP, op | 0);
    Atomics.store(diskCtrl, DCTRL_DISK, diskId | 0);
    Atomics.store(diskCtrl, DCTRL_OFF_LO, offVal >>> 0);
    Atomics.store(diskCtrl, DCTRL_OFF_HI, Math.floor(offVal / 4294967296) >>> 0);
    Atomics.store(diskCtrl, DCTRL_LEN_LO, lenVal >>> 0);
    Atomics.store(diskCtrl, DCTRL_LEN_HI, Math.floor(lenVal / 4294967296) >>> 0);
    Atomics.store(diskCtrl, DCTRL_ERR, 0);
    Atomics.store(diskCtrl, DCTRL_STATE, DSTATE_PENDING);
    diskSeq = (diskSeq + 1) | 0;
    Atomics.store(diskCtrl, DCTRL_SEQ, diskSeq);
    Atomics.notify(diskCtrl, DCTRL_SEQ, 1);
    if (diskWorkerNeedsWakeMsg && diskWorker) {
        diskWorker.postMessage({ op: "wake" });
    }

    const deadline = Date.now() + 60000;
    while (Atomics.load(diskCtrl, DCTRL_STATE) === DSTATE_PENDING) {
        const rem = deadline - Date.now();
        if (rem <= 0) {
            throw new Error(`OPFS disk op ${op} timed out`);
        }
        Atomics.wait(diskCtrl, DCTRL_STATE, DSTATE_PENDING, Math.min(rem, 5000));
    }

    const state = Atomics.load(diskCtrl, DCTRL_STATE);
    const err = Atomics.load(diskCtrl, DCTRL_ERR);
    if (state === DSTATE_ERROR || err !== 0) {
        const e = new Error(`OPFS disk op ${op} failed with errno ${err}`);
        e.errno = err || 5;
        throw e;
    }
    return readDiskU64(DCTRL_RET_LO, DCTRL_RET_HI);
}

function isRangeUnallocated(diskId, startByte, lenBytes) {
    const bitset = diskId === 0 ? diskSsdBitset : diskSwapBitset;
    if (!bitset || lenBytes <= 0) return false;
    const firstChunk = Math.floor(startByte / DISK_CHUNK_BYTES);
    const lastChunk = Math.floor((startByte + lenBytes - 1) / DISK_CHUNK_BYTES);
    for (let c = firstChunk; c <= lastChunk; c++) {
        const word = Atomics.load(bitset, c >>> 5);
        if ((word & (1 << (c & 31))) !== 0) {
            return false;
        }
    }
    return true;
}

function snapshotStorageStats() {
    if (!diskCtrl) {
        return {
            capacityBytes: SSD_CAPACITY_BYTES,
            allocatedBytes: 0,
            swapCapacityBytes: SWAP_CAPACITY_BYTES,
            swapAllocatedBytes: 0,
            chunkBytes: DISK_CHUNK_BYTES,
            writtenSinceTrimMiB: 0,
            totalTrimReclaimedBytes: 0,
            totalFlushedBytes: 0,
            memoryMiB: actualBootMemoryMiB,
        };
    }
    return {
        capacityBytes: SSD_CAPACITY_BYTES,
        allocatedBytes: (Atomics.load(diskCtrl, DCTRL_SSD_ALLOC_CHUNKS) >>> 0) * DISK_CHUNK_BYTES,
        swapCapacityBytes: SWAP_CAPACITY_BYTES,
        swapAllocatedBytes: (Atomics.load(diskCtrl, DCTRL_SWAP_ALLOC_CHUNKS) >>> 0) * DISK_CHUNK_BYTES,
        chunkBytes: DISK_CHUNK_BYTES,
        writtenSinceTrimMiB: Atomics.load(diskCtrl, DCTRL_WRITTEN_SINCE_TRIM_MB) >>> 0,
        totalTrimReclaimedBytes: readDiskU64(
            DCTRL_TOTAL_TRIM_RECLAIMED_LO,
            DCTRL_TOTAL_TRIM_RECLAIMED_HI
        ),
        totalFlushedBytes: readDiskU64(DCTRL_TOTAL_FLUSHED_LO, DCTRL_TOTAL_FLUSHED_HI),
        memoryMiB: actualBootMemoryMiB,
    };
}

function postStorageStats() {
    postToHost({
        type: "storage_stats",
        bootEpoch: currentBootEpoch,
        stats: snapshotStorageStats(),
    });
}

function wasmTailCallsSupported() {
    try {
        return WebAssembly.validate(new Uint8Array([
            0, 97, 115, 109, 1, 0, 0, 0,
            1, 6, 1, 96, 1, 127, 1, 127,
            3, 2, 1, 0,
            4, 4, 1, 112, 0, 1,
            10, 11, 1, 9, 0, 32, 0, 32, 0, 19, 0, 0, 11,
        ]));
    } catch (_) {
        return false;
    }
}

function waitForDiskWorkerMessage(worker, expectedTypes) {
    return new Promise((resolve, reject) => {
        const onMsg = (ev) => {
            const d = ev.data;
            if (!d) return;
            if (d.type === "init_error") {
                worker.removeEventListener("message", onMsg);
                worker.removeEventListener("error", onErr);
                reject(new Error(d.error || "OPFS disk worker initialization failed"));
                return;
            }
            if (expectedTypes.includes(d.type)) {
                worker.removeEventListener("message", onMsg);
                worker.removeEventListener("error", onErr);
                resolve(d);
            }
        };
        const onErr = (ev) => {
            worker.removeEventListener("message", onMsg);
            worker.removeEventListener("error", onErr);
            reject(new Error((ev && ev.message) || "OPFS disk worker crashed"));
        };
        worker.addEventListener("message", onMsg);
        worker.addEventListener("error", onErr);
    });
}

function postBootProgress(bootEpoch, stage, done, total, extra) {
    if (bootEpoch !== currentBootEpoch) return;
    const msg = {
        type: "boot_progress",
        bootEpoch,
        stage,
        done,
        total,
        loadedBytes: (extra && extra.loadedBytes) || 0,
        totalBytes: (extra && extra.totalBytes) || 0,
        memoryMiB: (extra && extra.memoryMiB) || 0,
    };
    postToHost(msg);
}

async function initDiskWorkerAndSab(cfg, bootEpoch) {
    if (diskWorker) {
        try {
            diskWorker.terminate();
        } catch (_) {}
        diskWorker = null;
    }
    const workerUrl = cfg.opfsDiskWorkerUrl;
    if (!workerUrl || typeof Worker !== "function" || typeof window !== "undefined") {
        // Requires Dedicated Worker context so `Atomics.wait` never runs on UI main thread.
        return { ready: false, hasLegacyData: false };
    }
    postBootProgress(bootEpoch, "preparing_storage", 10, 100);
    const worker = new Worker(workerUrl, { type: "classic", name: "dl-opfs-disk-worker" });
    diskWorker = worker;

    const forceReseed = Boolean(cfg.forceReseed);
    const seedCheckPromise = waitForDiskWorkerMessage(worker, ["seed_check"]);
    worker.postMessage({
        op: "needs_seed",
        opfsRootDir: cfg.opfsRootDir || "daat-locus-v1",
        forceReseed,
    });
    const seedCheck = await seedCheckPromise;

    let ssdSeedBuffer = null;
    if (seedCheck.needsSeed) {
        postBootProgress(bootEpoch, "preparing_storage", 45, 100);
        if (!cfg.ssdSeedUrl) {
            throw new Error("Missing linux/ssd-seed.bin.zst URL for first-boot SSD setup");
        }
        const compressedSeed = await fetchBinaryAsset(cfg.ssdSeedUrl);
        ssdSeedBuffer = await decompressIfNeeded(compressedSeed, cfg.fzstdUrl);
    }

    diskSab = new SharedArrayBuffer(DISK_SAB_BYTES);
    diskCtrl = new Int32Array(diskSab, 0, DISK_CTRL_BYTES / 4);
    diskData = new Uint8Array(diskSab, DISK_DATA_OFFSET, DISK_DATA_BYTES);
    diskSsdBitset = new Int32Array(diskSab, SSD_BITSET_OFFSET, SSD_BITSET_BYTES / 4);
    diskSwapBitset = new Int32Array(diskSab, SWAP_BITSET_OFFSET, SWAP_BITSET_BYTES / 4);
    diskSeq = 0;

    const readyPromise = waitForDiskWorkerMessage(worker, ["ready"]);
    const transfer = ssdSeedBuffer ? [ssdSeedBuffer] : [];
    worker.postMessage(
        {
            op: "init",
            opfsRootDir: cfg.opfsRootDir || "daat-locus-v1",
            sab: diskSab,
            ssdSeedBuffer,
            forceReseed,
        },
        transfer
    );
    await readyPromise;
    postBootProgress(bootEpoch, "preparing_storage", 100, 100);
    return { ready: true, hasLegacyData: Boolean(seedCheck.hasLegacyData) };
}

function mountOpfsBlockDevices(FS) {
    const disks = {
        "ssd.img": { diskId: 0, usableBytes: SSD_CAPACITY_BYTES, totalBytes: SSD_TOTAL_BYTES },
        "swap.img": { diskId: 1, usableBytes: SWAP_CAPACITY_BYTES, totalBytes: SWAP_TOTAL_BYTES },
    };

    const readTrimDoorbell = (buffer, offset, length) => {
        if (length < 24) return null;
        const view = new Uint8Array(buffer.buffer, buffer.byteOffset + offset, 24);
        for (let i = 0; i < 8; i++) {
            if (view[i] !== TRIM_DOORBELL_MAGIC[i]) return null;
        }
        const dv = new DataView(view.buffer, view.byteOffset, 24);
        const startLo = dv.getUint32(8, true);
        const startHi = dv.getUint32(12, true);
        const lenLo = dv.getUint32(16, true);
        const lenHi = dv.getUint32(20, true);
        return {
            startByte: startHi * 4294967296 + startLo,
            lenBytes: lenHi * 4294967296 + lenLo,
        };
    };

    const dirOps = {
        getattr(node) {
            const now = new Date();
            return {
                dev: 1,
                ino: node.id,
                mode: node.mode,
                nlink: 2,
                uid: 0,
                gid: 0,
                rdev: 0,
                size: 4096,
                atime: now,
                mtime: now,
                ctime: now,
                blksize: 4096,
                blocks: 0,
            };
        },
        lookup(parent, name) {
            const def = disks[name];
            if (!def) throw new FS.ErrnoError(44 /* ENOENT */);
            const node = FS.createNode(parent, name, S_IFREG | 0o600, 0);
            node.node_ops = fileNodeOps;
            node.stream_ops = fileStreamOps;
            node.__dlDisk = def;
            return node;
        },
        readdir() {
            return [".", "..", "ssd.img", "swap.img"];
        },
        setattr() {},
    };

    const fileNodeOps = {
        getattr(node) {
            const def = node.__dlDisk;
            const now = new Date();
            return {
                dev: 1,
                ino: node.id,
                mode: node.mode,
                nlink: 1,
                uid: 0,
                gid: 0,
                rdev: 0,
                size: def ? def.totalBytes : 0,
                atime: now,
                mtime: now,
                ctime: now,
                blksize: 4096,
                blocks: def ? Math.ceil(def.totalBytes / 512) : 0,
            };
        },
        setattr() {},
    };

    const fileStreamOps = {
        llseek(stream, offset, whence) {
            const def = stream.node.__dlDisk;
            const size = def ? def.totalBytes : 0;
            let pos = offset;
            if (whence === 1) pos += stream.position;
            else if (whence === 2) pos += size;
            if (pos < 0) throw new FS.ErrnoError(28 /* EINVAL */);
            return pos;
        },
        read(stream, buffer, offset, length, position) {
            const def = stream.node.__dlDisk;
            if (!def || length <= 0) return 0;
            const startPos = position === undefined ? stream.position : position;
            if (startPos < 0 || startPos >= def.totalBytes) return 0;
            const totalLen = Math.min(length, def.totalBytes - startPos);
            const dst = new Uint8Array(buffer.buffer, buffer.byteOffset + offset, totalLen);

            if (startPos >= def.usableBytes) {
                dst.fill(0);
                return totalLen;
            }
            const usableLen = Math.min(totalLen, def.usableBytes - startPos);
            if (totalLen > usableLen) {
                dst.fill(0, usableLen);
            }
            if (isRangeUnallocated(def.diskId, startPos, usableLen)) {
                dst.fill(0, 0, usableLen);
                return totalLen;
            }

            let done = 0;
            while (done < usableLen) {
                const take = Math.min(usableLen - done, DISK_DATA_BYTES);
                if (isRangeUnallocated(def.diskId, startPos + done, take)) {
                    dst.fill(0, done, done + take);
                } else {
                    diskSabCall(DOP_READ, def.diskId, startPos + done, take);
                    dst.set(diskData.subarray(0, take), done);
                }
                done += take;
            }
            return totalLen;
        },
        write(stream, buffer, offset, length, position) {
            const def = stream.node.__dlDisk;
            if (!def || length <= 0) return 0;
            const startPos = position === undefined ? stream.position : position;
            if (startPos < 0 || startPos >= def.totalBytes) return 0;

            if (startPos === def.usableBytes) {
                const trimCmd = readTrimDoorbell(buffer, offset, length);
                if (trimCmd && !isRangeUnallocated(def.diskId, trimCmd.startByte, trimCmd.lenBytes)) {
                    diskSabCall(DOP_TRIM, def.diskId, trimCmd.startByte, trimCmd.lenBytes);
                }
                return length;
            }
            if (startPos > def.usableBytes) {
                return length;
            }

            const usableLen = Math.min(length, def.usableBytes - startPos);
            const src = new Uint8Array(buffer.buffer, buffer.byteOffset + offset, usableLen);
            let done = 0;
            while (done < usableLen) {
                const take = Math.min(usableLen - done, DISK_DATA_BYTES);
                diskData.set(src.subarray(done, done + take), 0);
                diskSabCall(DOP_WRITE, def.diskId, startPos + done, take);
                done += take;
            }
            return length;
        },
    };

    const blkMountType = {
        mount() {
            const root = FS.createNode(null, "/", S_IFDIR | 0o755, 0);
            root.node_ops = dirOps;
            return root;
        },
        syncfs(_mount, _populate, callback) {
            try {
                if (diskCtrl) {
                    diskSabCall(DOP_FLUSH, 0, 0, 0);
                    diskSabCall(DOP_FLUSH, 1, 0, 0);
                    postStorageStats();
                }
                if (typeof callback === "function") callback(null);
            } catch (err) {
                if (typeof callback === "function") callback(err);
            }
        },
    };

    ensureMemfsDir(FS, "/disks", 0o755);
    FS.mount(blkMountType, {}, "/disks");
}

/** Incoming `/dev/ttyS0` byte accumulator for `dl-guestd` frame parsing. */
let rxBuffer = new Uint8Array(HEADER_LEN + MAX_FRAME_PAYLOAD * 2);
let rxLen = 0;

/** Host -> Guest PTY RX queue (with `0x01` escaped as `[0x01, 0x01]` for `-nographic` `mon:stdio`). */
const ptyRxQueue = [];
let ptyRxOffset = 0;
const ptyReadableListeners = new Set();
const ptySignalListeners = new Set();
let ptyPollNotifyCallbacks = [];
let ptyTermios = {
    iflag: 0,
    oflag: 0,
    cflag: 0x00BF, // CS8 | CREAD | HUPCL | B38400
    lflag: 0,
    cc: new Array(32).fill(0),
};

const customPty = {
    get readable() {
        return ptyRxQueue.length > 0;
    },
    get writable() {
        return true;
    },
    onReadable(cb) {
        if (typeof cb === "function") {
            ptyReadableListeners.add(cb);
        }
        return {
            dispose() {
                ptyReadableListeners.delete(cb);
            },
        };
    },
    onSignal(cb) {
        if (typeof cb === "function") {
            ptySignalListeners.add(cb);
        }
        return {
            dispose() {
                ptySignalListeners.delete(cb);
            },
        };
    },
    ioctl(name, arg) {
        if (name === "TCGETS") {
            return ptyTermios;
        }
        if (name === "TCSETS" && arg) {
            ptyTermios = {
                iflag: arg.iflag || 0,
                oflag: arg.oflag || 0,
                cflag: arg.cflag || 0,
                lflag: arg.lflag || 0,
                cc: Array.isArray(arg.cc) ? arg.cc.slice() : ptyTermios.cc,
            };
            return 0;
        }
        if (name === "TIOCGWINSZ") {
            return [80, 24];
        }
        return undefined;
    },
    read(length) {
        const maxLen = typeof length === "number" && length > 0 ? length : 0;
        if (maxLen === 0 || ptyRxQueue.length === 0) return new Uint8Array(0);
        const chunks = [];
        let total = 0;
        while (total < maxLen && ptyRxQueue.length > 0) {
            const head = ptyRxQueue[0];
            const avail = head.byteLength - ptyRxOffset;
            const take = Math.min(avail, maxLen - total);
            chunks.push(head.subarray(ptyRxOffset, ptyRxOffset + take));
            total += take;
            ptyRxOffset += take;
            if (ptyRxOffset >= head.byteLength) {
                ptyRxQueue.shift();
                ptyRxOffset = 0;
            }
        }
        if (chunks.length === 1) return chunks[0].slice();
        const out = new Uint8Array(total);
        let off = 0;
        for (const c of chunks) {
            out.set(c, off);
            off += c.byteLength;
        }
        return out;
    },
    write(data) {
        if (!data) return 0;
        const bytes =
            data instanceof Uint8Array
                ? data
                : ArrayBuffer.isView(data)
                ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
                : new Uint8Array(data);
        for (let i = 0; i < bytes.byteLength; i++) {
            appendRxByte(bytes[i]);
        }
        return bytes.byteLength;
    },
};

function sendGuestSerialBytes(rawBytes) {
    // QEMU `-nographic` multiplexes HMP Monitor on stdio via `0x01` (`Ctrl-A`).
    // Escape every literal `0x01` byte as `[0x01, 0x01]` so binary framing passes untouched.
    let extra = 0;
    for (let i = 0; i < rawBytes.byteLength; i++) {
        if (rawBytes[i] === 0x01) extra++;
    }
    let out;
    if (extra === 0) {
        out = rawBytes.slice();
    } else {
        out = new Uint8Array(rawBytes.byteLength + extra);
        let j = 0;
        for (let i = 0; i < rawBytes.byteLength; i++) {
            const b = rawBytes[i];
            if (b === 0x01) {
                out[j++] = 0x01;
                out[j++] = 0x01;
            } else {
                out[j++] = b;
            }
        }
    }
    ptyRxQueue.push(out);
    for (const cb of Array.from(ptyReadableListeners)) {
        try {
            cb();
        } catch (_) {}
    }
    if (ptyPollNotifyCallbacks.length > 0) {
        const pending = ptyPollNotifyCallbacks;
        ptyPollNotifyCallbacks = [];
        for (const cb of pending) {
            try {
                if (typeof cb === "function") cb();
                else if (cb && typeof cb.notify === "function") cb.notify();
            } catch (_) {}
        }
    }
}

function installTtyPollOverride(mod) {
    // Without this override, Emscripten's `TTY.stream_ops.poll` throws
    // `ErrnoError(1006)` (`PTY_askToWaitAgain`) and stalls QEMU's I/O loop.
    if (mod && mod.TTY && mod.TTY.stream_ops) {
        mod.TTY.stream_ops.poll = function (_stream, _timeout, notify) {
            if (!customPty.readable && notify != null) {
                if (typeof notify.registerCleanupFunc === "function") {
                    notify.registerCleanupFunc(() => {
                        const idx = ptyPollNotifyCallbacks.indexOf(notify);
                        if (idx !== -1) ptyPollNotifyCallbacks.splice(idx, 1);
                    });
                }
                ptyPollNotifyCallbacks.push(notify);
            }
            return (customPty.readable ? 1 : 0) | (customPty.writable ? 4 : 0);
        };
    }
}

function appendRxByte(byte) {
    if (rxLen >= rxBuffer.byteLength) {
        const next = new Uint8Array(rxBuffer.byteLength * 2);
        next.set(rxBuffer.subarray(0, rxLen), 0);
        rxBuffer = next;
    }
    rxBuffer[rxLen++] = byte & 0xFF;

    while (rxLen >= HEADER_LEN) {
        if (rxBuffer[0] !== MAGIC_0 || rxBuffer[1] !== MAGIC_1) {
            let magicPos = -1;
            for (let i = 1; i + 1 < rxLen; i++) {
                if (rxBuffer[i] === MAGIC_0 && rxBuffer[i + 1] === MAGIC_1) {
                    magicPos = i;
                    break;
                }
            }
            if (magicPos === -1) {
                rxBuffer[0] = rxBuffer[rxLen - 1];
                rxLen = rxBuffer[0] === MAGIC_0 ? 1 : 0;
                break;
            }
            rxBuffer.copyWithin(0, magicPos, rxLen);
            rxLen -= magicPos;
            if (rxLen < HEADER_LEN) break;
        }

        const tag = rxBuffer[2];
        const handleId =
            (rxBuffer[3] | (rxBuffer[4] << 8) | (rxBuffer[5] << 16) | (rxBuffer[6] << 24)) >>> 0;
        const payloadLen =
            (rxBuffer[7] | (rxBuffer[8] << 8) | (rxBuffer[9] << 16) | (rxBuffer[10] << 24)) >>> 0;

        if (payloadLen > MAX_FRAME_PAYLOAD) {
            rxBuffer.copyWithin(0, 2, rxLen);
            rxLen -= 2;
            continue;
        }
        const totalLen = HEADER_LEN + payloadLen;
        if (rxLen < totalLen) break;

        const payload = rxBuffer.slice(HEADER_LEN, totalLen);
        rxBuffer.copyWithin(0, totalLen, rxLen);
        rxLen -= totalLen;

        if (tag === 0x80) {
            bootGuestReadySeen = true;
        }

        postToHost(
            {
                type: "guest_frame",
                bootEpoch: currentBootEpoch,
                tag,
                handleId,
                payload: payload.buffer,
            },
            [payload.buffer]
        );
    }
}

function enqueueOpfsTask(fn) {
    opfsSyncQueue = opfsSyncQueue.then(fn).catch((err) => {
        console.warn("[dl-vm-worker] OPFS sync warning:", err);
    });
    return opfsSyncQueue;
}

function appendQueryParam(rawUrl, key, value) {
    const parsed = new URL(rawUrl, globalScope.location ? globalScope.location.href : undefined);
    parsed.searchParams.set(key, value);
    return parsed.toString();
}

async function fetchBinaryAsset(url) {
    const resp = await fetch(url, { credentials: "same-origin" });
    if (!resp.ok) {
        throw new Error(`HTTP ${resp.status} loading ${url}`);
    }
    return await resp.arrayBuffer();
}

async function fetchBinaryAssetWithProgress(url, fallbackBytes, onProgress) {
    const resp = await fetch(url, { credentials: "same-origin" });
    if (!resp.ok) {
        throw new Error(`HTTP ${resp.status} loading ${url}`);
    }
    const hasEncoding = Boolean(resp.headers.get("content-encoding"));
    const headerLen = Number(resp.headers.get("content-length") || 0);
    const expected =
        !hasEncoding && headerLen > 0
            ? headerLen
            : fallbackBytes > 0
            ? fallbackBytes
            : headerLen > 0
            ? headerLen
            : 0;
    if (!resp.body || typeof resp.body.getReader !== "function") {
        const buf = await resp.arrayBuffer();
        if (typeof onProgress === "function") {
            onProgress(buf.byteLength, buf.byteLength);
        }
        return buf;
    }
    const reader = resp.body.getReader();
    const chunks = [];
    let loaded = 0;
    for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        if (value && value.byteLength > 0) {
            chunks.push(value);
            loaded += value.byteLength;
            if (typeof onProgress === "function") {
                onProgress(loaded, Math.max(expected, loaded));
            }
        }
    }
    const out = new Uint8Array(loaded);
    let off = 0;
    for (const chunk of chunks) {
        out.set(chunk, off);
        off += chunk.byteLength;
    }
    if (typeof onProgress === "function") {
        onProgress(loaded, loaded);
    }
    return out.buffer;
}

function loadClassicScript(url) {
    return new Promise((resolve, reject) => {
        if (typeof importScripts === "function") {
            try {
                importScripts(url);
                resolve();
            } catch (err) {
                reject(err);
            }
            return;
        }
        const s = document.createElement("script");
        s.src = url;
        s.async = true;
        s.onload = () => resolve();
        s.onerror = () => reject(new Error(`Failed to load script ${url}`));
        document.head.appendChild(s);
    });
}

async function decompressIfNeeded(arrayBuffer, fzstdUrl) {
    const bytes = new Uint8Array(arrayBuffer);
    if (
        bytes.byteLength >= 4 &&
        bytes[0] === 0x28 &&
        bytes[1] === 0xB5 &&
        bytes[2] === 0x2F &&
        bytes[3] === 0xFD
    ) {
        if (typeof globalScope.DecompressionStream === "function") {
            try {
                const ds = new globalScope.DecompressionStream("zstd");
                const blob = new Blob([bytes]);
                return await new Response(blob.stream().pipeThrough(ds)).arrayBuffer();
            } catch (_) {
                // Fall back to bundled pure-JS `fzstd`.
            }
        }
        if (!globalScope.fzstd && fzstdUrl) {
            await loadClassicScript(fzstdUrl);
        }
        if (globalScope.fzstd && typeof globalScope.fzstd.decompress === "function") {
            const out = globalScope.fzstd.decompress(bytes);
            return out.buffer.slice(out.byteOffset, out.byteOffset + out.byteLength);
        }
        throw new Error(
            "Zstandard decompression requires fzstd.js or browser DecompressionStream('zstd')"
        );
    }
    if (bytes.byteLength >= 2 && bytes[0] === 0x1F && bytes[1] === 0x8B) {
        if (typeof globalScope.DecompressionStream !== "function") {
            throw new Error("DecompressionStream('gzip') is unavailable in this browser");
        }
        const ds = new globalScope.DecompressionStream("gzip");
        const blob = new Blob([bytes]);
        return await new Response(blob.stream().pipeThrough(ds)).arrayBuffer();
    }
    return arrayBuffer;
}

// ============================================================================
// OPFS Helpers
// ============================================================================

let opfsInitPromise = null;
let opfsInitRootName = null;

async function initOpfsHandles(opfsRootDirName) {
    const targetName = opfsRootDirName || "daat-locus-v1";
    if (opfsInitPromise && opfsInitRootName === targetName) {
        return await opfsInitPromise;
    }
    opfsInitRootName = targetName;
    opfsInitPromise = (async () => {
        if (
            !globalScope.navigator ||
            !globalScope.navigator.storage ||
            typeof globalScope.navigator.storage.getDirectory !== "function"
        ) {
            opfsRootHandle = null;
            opfsWorkspacesRoot = null;
            opfsLinuxHome = null;
            return;
        }
        try {
            const storageRoot = await globalScope.navigator.storage.getDirectory();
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

async function readOpfsFileBytes(fileHandle) {
    const file = await fileHandle.getFile();
    return new Uint8Array(await file.arrayBuffer());
}

async function ensureOpfsSubdir(baseHandle, relDir) {
    let cur = baseHandle;
    for (const seg of relDir.split("/").filter(Boolean)) {
        cur = await cur.getDirectoryHandle(seg, { create: true });
    }
    return cur;
}

async function persistOpfsDir(baseHandle, relPath) {
    if (!baseHandle || !relPath) return;
    await ensureOpfsSubdir(baseHandle, relPath);
}

async function persistOpfsFile(baseHandle, relPath, bytes) {
    if (!baseHandle || !relPath) return;
    const parts = relPath.split("/").filter(Boolean);
    const leaf = parts.pop();
    if (!leaf) return;
    const dir = await ensureOpfsSubdir(baseHandle, parts.join("/"));
    const fh = await dir.getFileHandle(leaf, { create: true });
    const writable = await fh.createWritable();
    await writable.write(bytes);
    await writable.close();
}

async function removeOpfsEntry(baseHandle, relPath) {
    if (!baseHandle || !relPath) return;
    const parts = relPath.split("/").filter(Boolean);
    const leaf = parts.pop();
    if (!leaf) return;
    let dir = baseHandle;
    for (const seg of parts) {
        try {
            dir = await dir.getDirectoryHandle(seg, { create: false });
        } catch (_) {
            return;
        }
    }
    try {
        await dir.removeEntry(leaf, { recursive: true });
    } catch (_) {}
}

async function snapshotOpfsTree(
    dirHandle,
    prefix = "",
    budget = { remaining: 32 * 1024 * 1024, maxFile: 16 * 1024 * 1024 }
) {
    const entries = [];
    if (!dirHandle || typeof dirHandle.entries !== "function" || budget.remaining <= 0) {
        return entries;
    }
    for await (const [name, handle] of dirHandle.entries()) {
        if (!name || name === "." || name === ".." || budget.remaining <= 0) continue;
        const rel = prefix ? `${prefix}/${name}` : name;
        if (handle.kind === "directory") {
            entries.push({ kind: "dir", rel });
            const sub = await snapshotOpfsTree(handle, rel, budget);
            entries.push(...sub);
        } else if (handle.kind === "file") {
            try {
                const file = await handle.getFile();
                if (file.size > budget.maxFile || file.size > budget.remaining) {
                    continue;
                }
                budget.remaining -= file.size;
                const bytes = new Uint8Array(await file.arrayBuffer());
                entries.push({ kind: "file", rel, bytes });
            } catch (_) {}
        }
    }
    return entries;
}

// ============================================================================
// Emscripten `MEMFS` Helpers & Live Write-Through / `/dl-port` Hooks
// ============================================================================

function ensureMemfsDir(FS, fullPath, mode = 0o755) {
    const parts = fullPath.split("/").filter(Boolean);
    let cur = "";
    for (const part of parts) {
        cur += "/" + part;
        try {
            const info = FS.analyzePath(cur);
            if (!info.exists) {
                FS.mkdir(cur, mode);
            }
        } catch (_) {
            try {
                FS.mkdir(cur, mode);
            } catch (_) {}
        }
    }
}

function clearMemfsChildren(FS, dirPath) {
    let entries;
    try {
        entries = FS.readdir(dirPath);
    } catch (_) {
        return;
    }
    for (const name of entries) {
        if (name === "." || name === "..") continue;
        const childPath = dirPath === "/" ? `/${name}` : `${dirPath}/${name}`;
        let st;
        try {
            st = FS.lstat(childPath);
        } catch (_) {
            continue;
        }
        if ((st.mode & S_IFMT) === S_IFDIR) {
            clearMemfsChildren(FS, childPath);
            try {
                FS.rmdir(childPath);
            } catch (_) {}
        } else {
            try {
                FS.unlink(childPath);
            } catch (_) {}
        }
    }
}

function removeMemfsEntry(FS, fullPath) {
    let st;
    try {
        st = FS.lstat(fullPath);
    } catch (_) {
        return;
    }
    if ((st.mode & S_IFMT) === S_IFDIR) {
        clearMemfsChildren(FS, fullPath);
        try {
            FS.rmdir(fullPath);
        } catch (_) {}
    } else {
        try {
            FS.unlink(fullPath);
        } catch (_) {}
    }
}

function writeMemfsFile(FS, fullPath, bytes, mode = 0o644) {
    const idx = fullPath.lastIndexOf("/");
    if (idx > 0) {
        ensureMemfsDir(FS, fullPath.slice(0, idx), 0o755);
    }
    FS.writeFile(fullPath, bytes, { mode });
}

function populateMemfsFromSnapshot(FS, guestBase, entries) {
    suppressOpfsMirror = true;
    try {
        ensureMemfsDir(FS, guestBase, 0o755);
        for (const item of entries) {
            const target = `${guestBase}/${item.rel}`;
            if (item.kind === "dir") {
                ensureMemfsDir(FS, target, 0o755);
            } else if (item.kind === "file") {
                writeMemfsFile(FS, target, item.bytes, 0o644);
            }
        }
    } finally {
        suppressOpfsMirror = false;
    }
}

function readMemfsNodeBytes(FS, node) {
    if (!node) return new Uint8Array(0);
    try {
        const len = node.usedBytes || 0;
        if (!node.contents || len === 0) return new Uint8Array(0);
        if (node.contents instanceof Uint8Array) {
            return node.contents.slice(0, len);
        }
        return new Uint8Array(node.contents).slice(0, len);
    } catch (_) {
        return new Uint8Array(0);
    }
}

function resolveOpfsTargetForHost9p(fullPath) {
    if (!fullPath || typeof fullPath !== "string") return null;
    if (fullPath.startsWith("/host9p/root/")) {
        const rel = fullPath.slice("/host9p/root/".length);
        if (!rel || !opfsLinuxHome) return null;
        return { base: opfsLinuxHome, rel, key: `root:${rel}` };
    }
    if (fullPath.startsWith("/host9p/workspace/")) {
        const rel = fullPath.slice("/host9p/workspace/".length);
        if (!rel) return null;
        const homeRel = parseGuestHomeRel(activeWorkspaceName);
        if (homeRel !== null) {
            if (!opfsLinuxHome) return null;
            const opfsRel = homeRel ? `${homeRel}/${rel}` : rel;
            return { base: opfsLinuxHome, rel: opfsRel, key: `root:${opfsRel}` };
        }
        if (!activeWorkspaceHandle) return null;
        return { base: activeWorkspaceHandle, rel, key: `${activeWorkspaceName}:${rel}` };
    }
    return null;
}

function scheduleOpfsWrite(fullPath, bytes) {
    const target = resolveOpfsTargetForHost9p(fullPath);
    if (!target) return;
    unsyncedOpfsPaths.add(target.key);
    enqueueOpfsTask(async () => {
        try {
            await persistOpfsFile(target.base, target.rel, bytes);
        } finally {
            unsyncedOpfsPaths.delete(target.key);
        }
    });
}

function scheduleOpfsMkdir(fullPath) {
    const target = resolveOpfsTargetForHost9p(fullPath);
    if (!target) return;
    enqueueOpfsTask(() => persistOpfsDir(target.base, target.rel));
}

function scheduleOpfsRemove(fullPath) {
    const target = resolveOpfsTargetForHost9p(fullPath);
    if (!target) return;
    unsyncedOpfsPaths.add(target.key);
    enqueueOpfsTask(async () => {
        try {
            await removeOpfsEntry(target.base, target.rel);
        } finally {
            unsyncedOpfsPaths.delete(target.key);
        }
    });
}

function inspectToolPortWrite(FS, node) {
    if (!node || activeToolPorts.size === 0) return;
    let fullPath;
    try {
        fullPath = FS.getPath(node);
    } catch (_) {
        return;
    }
    if (!fullPath.startsWith("/host9p/dl-port/") || !fullPath.endsWith("/requests")) return;
    const token = fullPath.slice("/host9p/dl-port/".length, -"/requests".length);
    const portState = activeToolPorts.get(token);
    if (!portState) return;
    const total = node.usedBytes || 0;
    if (total <= portState.requestsOffset) return;
    const raw =
        node.contents instanceof Uint8Array
            ? node.contents.subarray(portState.requestsOffset, total)
            : new Uint8Array(node.contents || []).subarray(portState.requestsOffset, total);
    const text = textDecoder.decode(raw);
    const lastNewline = text.lastIndexOf("\n");
    if (lastNewline < 0) return;
    const completeChunk = text.slice(0, lastNewline + 1);
    portState.requestsOffset += textEncoder.encode(completeChunk).byteLength;
    for (const line of completeChunk.split("\n")) {
        const trimmed = line.trim();
        if (!trimmed) continue;
        postToHost({
            type: "tool_port_request",
            bootEpoch: currentBootEpoch,
            token,
            line: trimmed,
        });
    }
}

function installMemfsHooks(FS) {
    const probeDir = "/__dl_hook_probe__";
    const probeFile = `${probeDir}/f`;
    FS.mkdir(probeDir, 0o755);
    FS.writeFile(probeFile, new Uint8Array(0));
    const fileNode = FS.lookupPath(probeFile).node;
    const fileStreamOps = fileNode.stream_ops;

    if (!fileStreamOps.__dlHooked) {
        fileStreamOps.__dlHooked = true;
        const origWrite = fileStreamOps.write;
        fileStreamOps.write = function (stream, buffer, offset, length, position, canOwn) {
            const ret = origWrite.call(this, stream, buffer, offset, length, position, canOwn);
            if (!suppressOpfsMirror && stream && stream.node) {
                inspectToolPortWrite(FS, stream.node);
            }
            return ret;
        };
    }

    FS.unlink(probeFile);
    FS.rmdir(probeDir);
}

// ============================================================================
// In-Browser L2 Ethernet / ARP / IPv4 / ICMP / Fake-IP DNS / TCP NAT <-> WISP v1
// ============================================================================

const NativeWebSocket = globalScope.WebSocket;
const ROUTER_MAC = [0x02, 0x00, 0x00, 0x00, 0x00, 0xFE];
const ROUTER_IP = [192, 168, 86, 1];
const GUEST_IP_DEFAULT = [192, 168, 86, 100];

const WISP_TYPE_CONNECT = 0x01;
const WISP_TYPE_DATA = 0x02;
const WISP_TYPE_CONTINUE = 0x03;
const WISP_TYPE_CLOSE = 0x04;

function internetChecksum(buf, offset, length) {
    let sum = 0;
    const end = offset + length;
    for (let i = offset; i < end - 1; i += 2) {
        sum += (buf[i] << 8) | buf[i + 1];
    }
    if (length & 1) {
        sum += buf[end - 1] << 8;
    }
    while (sum >>> 16) {
        sum = (sum & 0xFFFF) + (sum >>> 16);
    }
    return (~sum) & 0xFFFF;
}

function tcpChecksum(srcIp, dstIp, tcpSegment) {
    let sum = 0;
    sum += (srcIp[0] << 8) | srcIp[1];
    sum += (srcIp[2] << 8) | srcIp[3];
    sum += (dstIp[0] << 8) | dstIp[1];
    sum += (dstIp[2] << 8) | dstIp[3];
    sum += 6; // IPPROTO_TCP
    sum += tcpSegment.byteLength;
    for (let i = 0; i < tcpSegment.byteLength - 1; i += 2) {
        sum += (tcpSegment[i] << 8) | tcpSegment[i + 1];
    }
    if (tcpSegment.byteLength & 1) {
        sum += tcpSegment[tcpSegment.byteLength - 1] << 8;
    }
    while (sum >>> 16) {
        sum = (sum & 0xFFFF) + (sum >>> 16);
    }
    return (~sum) & 0xFFFF;
}

function udpChecksum(srcIp, dstIp, udpSegment) {
    let sum = 0;
    sum += (srcIp[0] << 8) | srcIp[1];
    sum += (srcIp[2] << 8) | srcIp[3];
    sum += (dstIp[0] << 8) | dstIp[1];
    sum += (dstIp[2] << 8) | dstIp[3];
    sum += 17; // IPPROTO_UDP
    sum += udpSegment.byteLength;
    for (let i = 0; i < udpSegment.byteLength - 1; i += 2) {
        sum += (udpSegment[i] << 8) | udpSegment[i + 1];
    }
    if (udpSegment.byteLength & 1) {
        sum += udpSegment[udpSegment.byteLength - 1] << 8;
    }
    while (sum >>> 16) {
        sum = (sum & 0xFFFF) + (sum >>> 16);
    }
    const res = (~sum) & 0xFFFF;
    return res === 0 ? 0xFFFF : res;
}

function ipKey(bytes) {
    return `${bytes[0]}.${bytes[1]}.${bytes[2]}.${bytes[3]}`;
}

function parseDnsQuery(udpPayload) {
    if (udpPayload.byteLength < 12) return null;
    const txId = (udpPayload[0] << 8) | udpPayload[1];
    const qdCount = (udpPayload[4] << 8) | udpPayload[5];
    if (qdCount < 1) return null;
    let off = 12;
    const labels = [];
    while (off < udpPayload.byteLength) {
        const len = udpPayload[off++];
        if (len === 0) break;
        if ((len & 0xC0) !== 0 || off + len > udpPayload.byteLength) return null;
        labels.push(textDecoder.decode(udpPayload.subarray(off, off + len)));
        off += len;
    }
    if (off + 4 > udpPayload.byteLength) return null;
    const qEnd = off + 4;
    const qType = (udpPayload[off] << 8) | udpPayload[off + 1];
    const qClass = (udpPayload[off + 2] << 8) | udpPayload[off + 3];
    return {
        txId,
        name: labels.join("."),
        qType,
        qClass,
        questionBytes: udpPayload.subarray(12, qEnd),
    };
}

function buildDnsResponse(query, flags, answerIpBytes) {
    const qLen = query.questionBytes.byteLength;
    const hasAnswer = Boolean(answerIpBytes);
    const out = new Uint8Array(12 + qLen + (hasAnswer ? 16 : 0));
    out[0] = (query.txId >>> 8) & 0xFF;
    out[1] = query.txId & 0xFF;
    out[2] = (flags >>> 8) & 0xFF;
    out[3] = flags & 0xFF;
    out[4] = 0;
    out[5] = 1; // QDCOUNT = 1
    out[6] = 0;
    out[7] = hasAnswer ? 1 : 0; // ANCOUNT
    out.set(query.questionBytes, 12);
    if (hasAnswer) {
        const aOff = 12 + qLen;
        out[aOff + 0] = 0xC0;
        out[aOff + 1] = 0x0C; // pointer to QNAME
        out[aOff + 2] = 0x00;
        out[aOff + 3] = 0x01; // TYPE A
        out[aOff + 4] = 0x00;
        out[aOff + 5] = 0x01; // CLASS IN
        out[aOff + 6] = 0x00;
        out[aOff + 7] = 0x00;
        out[aOff + 8] = 0x00;
        out[aOff + 9] = 60; // TTL 60s
        out[aOff + 10] = 0x00;
        out[aOff + 11] = 0x04; // RDLENGTH 4
        out.set(answerIpBytes, aOff + 12);
    }
    return out;
}

class WispNetworkBridge {
    constructor(relayUrl) {
        this.relayUrl = relayUrl || null;
        this.guestMac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
        this.sendEthFn = null;

        this.ws = null;
        this.wsOpen = false;
        this.wsConnecting = false;
        this.wsPendingFrames = [];
        this.nextStreamId = 1;
        this.stream0Window = 0;
        this.ipIdCounter = 1;

        this.nextFakeIpCounter = 1;
        this.hostToFakeIp = new Map();
        this.fakeIpToHost = new Map();

        this.tcpFlows = new Map(); // flowKey -> flow
        this.streamToTcp = new Map(); // streamId -> flow
        this.streamToDns = new Map(); // streamId -> { guestIp, guestPort, routerPort }
    }

    attachGuestSender(fn) {
        this.sendEthFn = fn;
    }

    close() {
        this.tcpFlows.clear();
        this.streamToTcp.clear();
        this.streamToDns.clear();
        if (this.ws) {
            try {
                this.ws.close();
            } catch (_) {}
            this.ws = null;
        }
        this.wsOpen = false;
        this.wsConnecting = false;
    }

    allocFakeIp(hostname) {
        const lower = hostname.toLowerCase();
        const existing = this.hostToFakeIp.get(lower);
        if (existing) return existing;
        const idx = this.nextFakeIpCounter++;
        if (this.nextFakeIpCounter >= 16384 * 256) {
            this.nextFakeIpCounter = 1;
        }
        const b1 = 64 + ((idx >>> 16) & 0x3F);
        const b2 = (idx >>> 8) & 0xFF;
        const b3 = (idx & 0xFE) | 1;
        const bytes = [100, b1, b2, b3];
        const key = ipKey(bytes);
        const prev = this.fakeIpToHost.get(key);
        if (prev) this.hostToFakeIp.delete(prev);
        this.fakeIpToHost.set(key, lower);
        this.hostToFakeIp.set(lower, bytes);
        return bytes;
    }

    ensureWispSocket() {
        if (!this.relayUrl) return false;
        if (this.ws && (this.ws.readyState === 0 || this.ws.readyState === 1)) {
            return true;
        }
        this.wsConnecting = true;
        this.wsOpen = false;
        this.stream0Window = 0;
        const ws = new NativeWebSocket(this.relayUrl);
        ws.binaryType = "arraybuffer";
        this.ws = ws;

        ws.addEventListener("open", () => {
            if (this.ws !== ws) return;
            this.wsOpen = true;
            this.wsConnecting = false;
            this.flushWispQueue();
        });

        ws.addEventListener("message", (ev) => {
            if (this.ws !== ws || !(ev.data instanceof ArrayBuffer)) return;
            const bytes = new Uint8Array(ev.data);
            if (bytes.byteLength < 5) return;
            const type = bytes[0];
            const streamId =
                (bytes[1] | (bytes[2] << 8) | (bytes[3] << 16) | (bytes[4] << 24)) >>> 0;
            const payload = bytes.subarray(5);
            this.handleWispFrame(type, streamId, payload);
        });

        const handleClose = () => {
            if (this.ws !== ws) return;
            this.ws = null;
            this.wsOpen = false;
            this.wsConnecting = false;
            for (const flow of this.tcpFlows.values()) {
                this.sendTcpPacket(flow, 0x14 /* RST|ACK */, null);
            }
            this.tcpFlows.clear();
            this.streamToTcp.clear();
            this.streamToDns.clear();
            this.wsPendingFrames = [];
        };
        ws.addEventListener("close", handleClose);
        ws.addEventListener("error", handleClose);
        return true;
    }

    sendWispRaw(frame, streamId = 0) {
        if (!this.ensureWispSocket()) return;
        const isData = frame[0] === WISP_TYPE_DATA;
        if (!this.wsOpen || (isData && streamId > 0 && !this.canSendData(streamId))) {
            this.wsPendingFrames.push({ frame, streamId });
            return;
        }
        if (isData && streamId > 0) {
            this.consumeWindow(streamId);
        }
        try {
            this.ws.send(frame);
        } catch (_) {}
    }

    canSendData(streamId) {
        const flow = this.streamToTcp.get(streamId);
        if (flow) return flow.window > 0;
        return this.stream0Window > 0;
    }

    consumeWindow(streamId) {
        const flow = this.streamToTcp.get(streamId);
        if (flow && flow.window > 0) {
            flow.window--;
        } else if (this.stream0Window > 0) {
            this.stream0Window--;
        }
    }

    flushWispQueue() {
        if (!this.wsOpen || !this.ws || this.wsPendingFrames.length === 0) return;
        const remaining = [];
        for (const item of this.wsPendingFrames) {
            const isData = item.frame[0] === WISP_TYPE_DATA;
            if (isData && item.streamId > 0 && !this.canSendData(item.streamId)) {
                remaining.push(item);
                continue;
            }
            if (isData && item.streamId > 0) {
                this.consumeWindow(item.streamId);
            }
            try {
                this.ws.send(item.frame);
            } catch (_) {}
        }
        this.wsPendingFrames = remaining;
    }

    wispConnect(streamId, streamType, port, host) {
        const hb = textEncoder.encode(host);
        const frame = new Uint8Array(5 + 3 + hb.byteLength);
        frame[0] = WISP_TYPE_CONNECT;
        frame[1] = streamId & 0xFF;
        frame[2] = (streamId >>> 8) & 0xFF;
        frame[3] = (streamId >>> 16) & 0xFF;
        frame[4] = (streamId >>> 24) & 0xFF;
        frame[5] = streamType;
        frame[6] = port & 0xFF;
        frame[7] = (port >>> 8) & 0xFF;
        frame.set(hb, 8);
        this.sendWispRaw(frame, 0);
    }

    wispData(streamId, payload) {
        const frame = new Uint8Array(5 + payload.byteLength);
        frame[0] = WISP_TYPE_DATA;
        frame[1] = streamId & 0xFF;
        frame[2] = (streamId >>> 8) & 0xFF;
        frame[3] = (streamId >>> 16) & 0xFF;
        frame[4] = (streamId >>> 24) & 0xFF;
        frame.set(payload, 5);
        this.sendWispRaw(frame, streamId);
    }

    wispClose(streamId, reason = 0x02) {
        const frame = new Uint8Array(6);
        frame[0] = WISP_TYPE_CLOSE;
        frame[1] = streamId & 0xFF;
        frame[2] = (streamId >>> 8) & 0xFF;
        frame[3] = (streamId >>> 16) & 0xFF;
        frame[4] = (streamId >>> 24) & 0xFF;
        frame[5] = reason & 0xFF;
        this.sendWispRaw(frame, 0);
    }

    disposeFlow(flow) {
        if (flow.rtoTimer) {
            clearTimeout(flow.rtoTimer);
            flow.rtoTimer = null;
        }
        if (flow.zwpTimer) {
            clearTimeout(flow.zwpTimer);
            flow.zwpTimer = null;
        }
        if (flow.cleanupTimer) {
            clearTimeout(flow.cleanupTimer);
            flow.cleanupTimer = null;
        }
        this.tcpFlows.delete(flow.key);
        this.streamToTcp.delete(flow.streamId);
    }

    scheduleFlowCleanup(flow, delayMs = 10000) {
        if (flow.cleanupTimer) clearTimeout(flow.cleanupTimer);
        flow.cleanupTimer = setTimeout(() => {
            this.disposeFlow(flow);
        }, delayMs);
    }

    armRtoTimer(flow) {
        if (flow.rtoTimer || flow.unacked.length === 0) return;
        flow.rtoTimer = setTimeout(() => {
            flow.rtoTimer = null;
            if (!this.tcpFlows.has(flow.key) || flow.unacked.length === 0) return;
            const head = flow.unacked[0];
            if (Date.now() - head.sentAt >= 250) {
                head.sentAt = Date.now();
                this.sendTcpPacketAtSeq(flow, head.seq, 0x18 /* PSH|ACK */, head.seg, false);
            }
            this.armRtoTimer(flow);
        }, 250);
    }

    armZeroWndProbe(flow) {
        if (flow.zwpTimer || flow.guestWnd > 0 || flow.rxQueue.length === 0) return;
        flow.zwpTimer = setTimeout(() => {
            flow.zwpTimer = null;
            if (!this.tcpFlows.has(flow.key) || flow.rxQueue.length === 0) return;
            if (flow.guestWnd > 0) {
                this.pumpFlowRx(flow);
                return;
            }
            if (flow.unacked.length === 0) {
                const head = flow.rxQueue[0];
                const seg = head.slice(flow.rxQueueOffset, flow.rxQueueOffset + 1);
                flow.rxQueueOffset += 1;
                flow.rxQueueBytes -= 1;
                if (flow.rxQueueOffset >= head.byteLength) {
                    flow.rxQueue.shift();
                    flow.rxQueueOffset = 0;
                }
                const segSeq = flow.mySeq >>> 0;
                this.sendTcpPacketAtSeq(flow, segSeq, 0x18 /* PSH|ACK */, seg, false);
                flow.unacked.push({ seq: segSeq, len: 1, seg, sentAt: Date.now() });
                flow.mySeq = (flow.mySeq + 1) >>> 0;
                this.armRtoTimer(flow);
            }
            this.armZeroWndProbe(flow);
        }, 200);
    }

    pumpFlowRx(flow) {
        if (!this.tcpFlows.has(flow.key)) return;
        const MSS = 1400;
        const maxInFlight = Math.min(24 * MSS, flow.guestWnd);
        while (flow.rxQueue.length > 0) {
            const inFlight = (flow.mySeq - flow.lastGuestAck) >>> 0;
            if (inFlight >= maxInFlight) {
                if (flow.guestWnd === 0) {
                    this.armZeroWndProbe(flow);
                }
                break;
            }
            const allow = Math.min(MSS, maxInFlight - inFlight);
            const head = flow.rxQueue[0];
            const avail = head.byteLength - flow.rxQueueOffset;
            const take = Math.min(allow, avail);
            const seg = head.slice(flow.rxQueueOffset, flow.rxQueueOffset + take);
            flow.rxQueueOffset += take;
            flow.rxQueueBytes -= take;
            if (flow.rxQueueOffset >= head.byteLength) {
                flow.rxQueue.shift();
                flow.rxQueueOffset = 0;
            }
            const segSeq = flow.mySeq >>> 0;
            this.sendTcpPacketAtSeq(flow, segSeq, 0x18 /* PSH|ACK */, seg, false);
            flow.unacked.push({ seq: segSeq, len: seg.byteLength, seg, sentAt: Date.now() });
            flow.mySeq = (flow.mySeq + seg.byteLength) >>> 0;
            this.armRtoTimer(flow);
        }
        if (flow.rxQueue.length === 0 && flow.wispClosed && !flow.finSent) {
            flow.finSent = true;
            flow.finSeq = flow.mySeq >>> 0;
            this.sendTcpPacketAtSeq(flow, flow.finSeq, 0x11 /* FIN|ACK */, null, false);
            flow.mySeq = (flow.mySeq + 1) >>> 0;
            this.scheduleFlowCleanup(flow, 10000);
        }
    }

    handleWispFrame(type, streamId, payload) {
        if (type === WISP_TYPE_CONTINUE && payload.byteLength >= 4) {
            const win =
                (payload[0] | (payload[1] << 8) | (payload[2] << 16) | (payload[3] << 24)) >>> 0;
            if (streamId === 0) {
                this.stream0Window = win;
            } else {
                const flow = this.streamToTcp.get(streamId);
                if (flow) flow.window = win;
            }
            this.flushWispQueue();
            return;
        }

        if (type === WISP_TYPE_DATA) {
            const dnsEntry = this.streamToDns.get(streamId);
            if (dnsEntry) {
                this.sendUdpPacket(
                    ROUTER_IP,
                    dnsEntry.guestIp,
                    dnsEntry.routerPort,
                    dnsEntry.guestPort,
                    payload
                );
                this.streamToDns.delete(streamId);
                this.wispClose(streamId, 0x02);
                return;
            }
            const flow = this.streamToTcp.get(streamId);
            if (!flow) return;
            flow.rxBytes += payload.byteLength;
            flow.rxQueue.push(payload.slice());
            flow.rxQueueBytes += payload.byteLength;
            this.pumpFlowRx(flow);
            return;
        }

        if (type === WISP_TYPE_CLOSE) {
            this.streamToDns.delete(streamId);
            const flow = this.streamToTcp.get(streamId);
            if (!flow) return;
            const reason = payload.byteLength > 0 ? payload[0] : 0x02;
            if (
                reason === 0x41 ||
                reason === 0x42 ||
                reason === 0x47 ||
                (flow.rxBytes === 0 && !flow.established && flow.rxQueueBytes === 0)
            ) {
                this.sendTcpPacket(flow, 0x14 /* RST|ACK */, null);
                this.disposeFlow(flow);
                return;
            }
            flow.wispClosed = true;
            this.pumpFlowRx(flow);
        }
    }

    emitEthernet(etherType, payload) {
        if (!this.sendEthFn) return;
        const frame = new Uint8Array(14 + payload.byteLength);
        frame.set(this.guestMac, 0);
        frame.set(ROUTER_MAC, 6);
        frame[12] = (etherType >>> 8) & 0xFF;
        frame[13] = etherType & 0xFF;
        frame.set(payload, 14);
        this.sendEthFn(frame);
    }

    emitIpv4(srcIp, dstIp, proto, l4Payload) {
        const ipLen = 20 + l4Payload.byteLength;
        const pkt = new Uint8Array(ipLen);
        const id = this.ipIdCounter++ & 0xFFFF;
        pkt[0] = 0x45;
        pkt[1] = 0x00;
        pkt[2] = (ipLen >>> 8) & 0xFF;
        pkt[3] = ipLen & 0xFF;
        pkt[4] = (id >>> 8) & 0xFF;
        pkt[5] = id & 0xFF;
        pkt[6] = 0x40; // DF
        pkt[7] = 0x00;
        pkt[8] = 64; // TTL
        pkt[9] = proto;
        pkt.set(srcIp, 12);
        pkt.set(dstIp, 16);
        const csum = internetChecksum(pkt, 0, 20);
        pkt[10] = (csum >>> 8) & 0xFF;
        pkt[11] = csum & 0xFF;
        pkt.set(l4Payload, 20);
        this.emitEthernet(0x0800, pkt);
    }

    sendUdpPacket(srcIp, dstIp, srcPort, dstPort, payload) {
        const len = 8 + payload.byteLength;
        const udp = new Uint8Array(len);
        udp[0] = (srcPort >>> 8) & 0xFF;
        udp[1] = srcPort & 0xFF;
        udp[2] = (dstPort >>> 8) & 0xFF;
        udp[3] = dstPort & 0xFF;
        udp[4] = (len >>> 8) & 0xFF;
        udp[5] = len & 0xFF;
        udp.set(payload, 8);
        const csum = udpChecksum(srcIp, dstIp, udp);
        udp[6] = (csum >>> 8) & 0xFF;
        udp[7] = csum & 0xFF;
        this.emitIpv4(srcIp, dstIp, 17, udp);
    }

    sendTcpPacketAtSeq(flow, seqNum, flags, payload, includeMss = false) {
        const optLen = includeMss ? 4 : 0;
        const hdrLen = 20 + optLen;
        const pLen = payload ? payload.byteLength : 0;
        const seg = new Uint8Array(hdrLen + pLen);
        const dv = new DataView(seg.buffer);
        dv.setUint16(0, flow.dstPort, false);
        dv.setUint16(2, flow.srcPort, false);
        dv.setUint32(4, seqNum >>> 0, false);
        dv.setUint32(8, (flags & 0x10) ? (flow.guestSeq >>> 0) : 0, false);
        seg[12] = ((hdrLen / 4) << 4) & 0xF0;
        seg[13] = flags & 0xFF;
        dv.setUint16(14, 65535, false);
        if (includeMss) {
            seg[20] = 2; // MSS option
            seg[21] = 4;
            seg[22] = (1400 >>> 8) & 0xFF;
            seg[23] = 1400 & 0xFF;
        }
        if (pLen > 0) {
            seg.set(payload, hdrLen);
        }
        const csum = tcpChecksum(flow.dstIp, flow.srcIp, seg);
        dv.setUint16(16, csum, false);
        this.emitIpv4(flow.dstIp, flow.srcIp, 6, seg);
    }

    sendTcpPacket(flow, flags, payload, includeMss = false) {
        this.sendTcpPacketAtSeq(flow, flow.mySeq, flags, payload, includeMss);
    }

    handleGuestEthernet(frame) {
        if (frame.byteLength < 14) return;
        this.guestMac = [frame[6], frame[7], frame[8], frame[9], frame[10], frame[11]];
        const etherType = (frame[12] << 8) | frame[13];
        const l3 = frame.subarray(14);

        if (etherType === 0x0806) {
            this.handleArp(l3);
        } else if (etherType === 0x0800) {
            this.handleIpv4(l3);
        }
    }

    handleArp(arp) {
        if (arp.byteLength < 28) return;
        const oper = (arp[6] << 8) | arp[7];
        if (oper !== 1) return; // ARP request only
        const tpa = arp.subarray(24, 28);
        if (
            tpa[0] !== ROUTER_IP[0] ||
            tpa[1] !== ROUTER_IP[1] ||
            tpa[2] !== ROUTER_IP[2] ||
            tpa[3] !== ROUTER_IP[3]
        ) {
            return;
        }
        const reply = new Uint8Array(28);
        reply[0] = 0; reply[1] = 1; // Ethernet
        reply[2] = 0x08; reply[3] = 0x00; // IPv4
        reply[4] = 6; reply[5] = 4;
        reply[6] = 0; reply[7] = 2; // ARP reply
        reply.set(ROUTER_MAC, 8);
        reply.set(ROUTER_IP, 14);
        reply.set(arp.subarray(8, 14), 18);
        reply.set(arp.subarray(14, 18), 24);
        this.emitEthernet(0x0806, reply);
    }

    handleIpv4(pkt) {
        if (pkt.byteLength < 20) return;
        const version = pkt[0] >>> 4;
        const ihl = (pkt[0] & 0x0F) * 4;
        if (version !== 4 || ihl < 20 || pkt.byteLength < ihl) return;
        const totalLen = (pkt[2] << 8) | pkt[3];
        const end = Math.min(pkt.byteLength, totalLen);
        const proto = pkt[9];
        const srcIp = [pkt[12], pkt[13], pkt[14], pkt[15]];
        const dstIp = [pkt[16], pkt[17], pkt[18], pkt[19]];
        const l4 = pkt.subarray(ihl, end);

        if (proto === 1) {
            this.handleIcmp(srcIp, dstIp, l4);
        } else if (proto === 17) {
            this.handleUdp(srcIp, dstIp, l4);
        } else if (proto === 6) {
            this.handleTcp(srcIp, dstIp, l4);
        }
    }

    handleIcmp(srcIp, dstIp, icmp) {
        if (icmp.byteLength < 8) return;
        if (icmp[0] !== 8) return; // Echo request
        if (
            dstIp[0] === ROUTER_IP[0] &&
            dstIp[1] === ROUTER_IP[1] &&
            dstIp[2] === ROUTER_IP[2] &&
            dstIp[3] === ROUTER_IP[3]
        ) {
            const reply = icmp.slice();
            reply[0] = 0; // Echo reply
            reply[2] = 0;
            reply[3] = 0;
            const csum = internetChecksum(reply, 0, reply.byteLength);
            reply[2] = (csum >>> 8) & 0xFF;
            reply[3] = csum & 0xFF;
            this.emitIpv4(dstIp, srcIp, 1, reply);
            return;
        }
        // ICMP Destination Host Unreachable for external pings so `ping` exits fast.
        const unreach = new Uint8Array(8 + 20 + Math.min(8, icmp.byteLength));
        unreach[0] = 3;
        unreach[1] = 0;
        const ipHdr = new Uint8Array(20);
        ipHdr[0] = 0x45;
        ipHdr[9] = 1;
        ipHdr.set(srcIp, 12);
        ipHdr.set(dstIp, 16);
        unreach.set(ipHdr, 8);
        unreach.set(icmp.subarray(0, Math.min(8, icmp.byteLength)), 28);
        const csum = internetChecksum(unreach, 0, unreach.byteLength);
        unreach[2] = (csum >>> 8) & 0xFF;
        unreach[3] = csum & 0xFF;
        this.emitIpv4(ROUTER_IP, srcIp, 1, unreach);
    }

    handleUdp(srcIp, dstIp, udp) {
        if (udp.byteLength < 8) return;
        const srcPort = (udp[0] << 8) | udp[1];
        const dstPort = (udp[2] << 8) | udp[3];
        const len = (udp[4] << 8) | udp[5];
        const payload = udp.subarray(8, Math.min(udp.byteLength, len));

        if (dstPort !== 53) return;
        const query = parseDnsQuery(payload);
        if (!query) return;

        if (!this.relayUrl) {
            const fail = buildDnsResponse(query, 0x8182 /* SERVFAIL */, null);
            this.sendUdpPacket(dstIp, srcIp, dstPort, srcPort, fail);
            return;
        }

        if (query.qType === 1 && query.name) {
            // Instant synthetic Fake-IP (`100.64.0.0/10`) reply so WISP receives the
            // real domain name instead of a raw IPv4 literal.
            const fakeIp = this.allocFakeIp(query.name);
            const resp = buildDnsResponse(query, 0x8180 /* NOERROR */, fakeIp);
            this.sendUdpPacket(dstIp, srcIp, dstPort, srcPort, resp);
            return;
        }
        if (query.qType === 28) {
            // Return empty NOERROR for AAAA so musl uses IPv4 immediately.
            const resp = buildDnsResponse(query, 0x8180 /* NOERROR */, null);
            this.sendUdpPacket(dstIp, srcIp, dstPort, srcPort, resp);
            return;
        }

        const streamId = this.nextStreamId++;
        this.streamToDns.set(streamId, {
            guestIp: srcIp,
            guestPort: srcPort,
            routerPort: dstPort,
        });
        this.wispConnect(streamId, 0x02 /* UDP */, 53, "1.1.1.1");
        this.wispData(streamId, payload);
    }

    handleTcp(srcIp, dstIp, seg) {
        if (seg.byteLength < 20) return;
        const dv = new DataView(seg.buffer, seg.byteOffset, seg.byteLength);
        const srcPort = dv.getUint16(0, false);
        const dstPort = dv.getUint16(2, false);
        const seq = dv.getUint32(4, false) >>> 0;
        const ack = dv.getUint32(8, false) >>> 0;
        const dataOff = ((seg[12] >>> 4) & 0x0F) * 4;
        const flags = seg[13];
        const advertWnd = dv.getUint16(14, false);
        if (dataOff < 20 || dataOff > seg.byteLength) return;
        const payload = seg.subarray(dataOff);

        const syn = (flags & 0x02) !== 0;
        const fin = (flags & 0x01) !== 0;
        const rst = (flags & 0x04) !== 0;
        const hasAck = (flags & 0x10) !== 0;
        const key = `${ipKey(srcIp)}:${srcPort}->${ipKey(dstIp)}:${dstPort}`;

        if (rst) {
            const flow = this.tcpFlows.get(key);
            if (flow) {
                const sid = flow.streamId;
                const shouldCloseWisp = !flow.wispClosed;
                this.disposeFlow(flow);
                if (shouldCloseWisp) {
                    this.wispClose(sid, 0x02);
                }
            }
            return;
        }

        if (syn) {
            if (!this.relayUrl) {
                const dummy = {
                    srcIp,
                    dstIp,
                    srcPort,
                    dstPort,
                    mySeq: 0,
                    guestSeq: (seq + 1) >>> 0,
                };
                this.sendTcpPacket(dummy, 0x14 /* RST|ACK */, null);
                return;
            }
            const existing = this.tcpFlows.get(key);
            if (existing) {
                // Re-send SYN|ACK at initial sequence number for duplicate SYN.
                this.sendTcpPacketAtSeq(existing, (existing.initSeq) >>> 0, 0x12 /* SYN|ACK */, null, true);
                return;
            }
            const targetHost = this.fakeIpToHost.get(ipKey(dstIp)) || ipKey(dstIp);
            const streamId = this.nextStreamId++;
            const initSeq = (Math.floor(Math.random() * 0x7FFFFFFF) + 1) >>> 0;
            const flow = {
                key,
                streamId,
                srcIp,
                dstIp,
                srcPort,
                dstPort,
                initSeq,
                mySeq: initSeq,
                lastGuestAck: (initSeq + 1) >>> 0,
                guestSeq: (seq + 1) >>> 0,
                guestWnd: advertWnd > 0 ? advertWnd : 65535,
                window: this.stream0Window > 0 ? this.stream0Window : 128,
                established: false,
                wispClosed: false,
                finSent: false,
                finSeq: 0,
                rxBytes: 0,
                rxQueue: [],
                rxQueueOffset: 0,
                rxQueueBytes: 0,
                unacked: [],
                dupAckCount: 0,
                rtoTimer: null,
                zwpTimer: null,
                cleanupTimer: null,
            };
            this.tcpFlows.set(key, flow);
            this.streamToTcp.set(streamId, flow);
            this.wispConnect(streamId, 0x01 /* TCP */, dstPort, targetHost);
            this.sendTcpPacketAtSeq(flow, initSeq, 0x12 /* SYN|ACK */, null, true);
            flow.mySeq = (initSeq + 1) >>> 0;
            return;
        }

        const flow = this.tcpFlows.get(key);
        if (!flow) {
            const dummy = {
                srcIp,
                dstIp,
                srcPort,
                dstPort,
                mySeq: ack,
                guestSeq: (seq + payload.byteLength + (fin ? 1 : 0)) >>> 0,
            };
            this.sendTcpPacket(dummy, 0x14 /* RST|ACK */, null);
            return;
        }

        flow.established = true;
        const prevWnd = flow.guestWnd;
        flow.guestWnd = advertWnd;
        if (advertWnd > 0 && flow.zwpTimer) {
            clearTimeout(flow.zwpTimer);
            flow.zwpTimer = null;
        }

        if (hasAck) {
            const ackedDelta = (ack - flow.lastGuestAck) | 0;
            if (ackedDelta > 0) {
                flow.lastGuestAck = ack;
                flow.dupAckCount = 0;
                while (flow.unacked.length > 0) {
                    const u = flow.unacked[0];
                    const endSeq = (u.seq + u.len) >>> 0;
                    if (((ack - endSeq) | 0) >= 0) {
                        flow.unacked.shift();
                    } else {
                        break;
                    }
                }
                if (flow.unacked.length === 0 && flow.rtoTimer) {
                    clearTimeout(flow.rtoTimer);
                    flow.rtoTimer = null;
                }
                this.pumpFlowRx(flow);
            } else if (ackedDelta === 0 && advertWnd > prevWnd) {
                this.pumpFlowRx(flow);
            } else if (ackedDelta === 0 && payload.byteLength === 0 && !fin && !syn && flow.unacked.length > 0) {
                flow.dupAckCount++;
                if (flow.dupAckCount === 3) {
                    const head = flow.unacked[0];
                    head.sentAt = Date.now();
                    this.sendTcpPacketAtSeq(flow, head.seq, 0x18 /* PSH|ACK */, head.seg, false);
                }
            }
        }

        if (payload.byteLength > 0) {
            const diff = (seq - flow.guestSeq) | 0;
            if (diff === 0) {
                flow.guestSeq = (flow.guestSeq + payload.byteLength) >>> 0;
                this.sendTcpPacket(flow, 0x10 /* ACK */, null);
                if (!flow.wispClosed) {
                    this.wispData(flow.streamId, payload);
                }
            } else if (diff < 0 && diff + payload.byteLength > 0) {
                // Partially overlapping retransmit: forward only the new suffix.
                const fresh = payload.subarray(-diff);
                flow.guestSeq = (flow.guestSeq + fresh.byteLength) >>> 0;
                this.sendTcpPacket(flow, 0x10 /* ACK */, null);
                if (!flow.wispClosed) {
                    this.wispData(flow.streamId, fresh);
                }
            } else {
                // Duplicate or out-of-order segment: re-ACK expected seq.
                this.sendTcpPacket(flow, 0x10 /* ACK */, null);
            }
        }

        if (fin && ((seq + payload.byteLength - flow.guestSeq) | 0) === 0) {
            flow.guestSeq = (flow.guestSeq + 1) >>> 0;
            this.sendTcpPacket(flow, 0x10 /* ACK */, null);
            if (!flow.wispClosed) {
                flow.wispClosed = true;
                this.wispClose(flow.streamId, 0x02);
            }
            if (!flow.finSent && flow.rxQueue.length === 0) {
                flow.finSent = true;
                flow.finSeq = flow.mySeq >>> 0;
                this.sendTcpPacketAtSeq(flow, flow.finSeq, 0x11 /* FIN|ACK */, null, false);
                flow.mySeq = (flow.mySeq + 1) >>> 0;
            }
            this.scheduleFlowCleanup(flow, 10000);
        }
    }
}

function installLocalNetWebSocketInterceptor(bridge) {
    function LocalNetWS(url) {
        if (/^wss?:\/\/(127\.0\.0\.1|localhost):7002\b/i.test(String(url))) {
            this.url = String(url);
            this.binaryType = "arraybuffer";
            this.readyState = 0; // CONNECTING
            this.bufferedAmount = 0;
            this.onopen = null;
            this.onmessage = null;
            this.onclose = null;
            this.onerror = null;
            this._listeners = { open: [], message: [], close: [], error: [] };
            this._rxStream = new Uint8Array(0);
            const selfWs = this;

            bridge.attachGuestSender((ethFrame) => {
                if (selfWs.readyState !== 1) return;
                const pkt = new Uint8Array(4 + ethFrame.byteLength);
                const dv = new DataView(pkt.buffer);
                dv.setUint32(0, ethFrame.byteLength, false);
                pkt.set(ethFrame, 4);
                selfWs._dispatch("message", { data: pkt.buffer });
            });

            setTimeout(() => {
                selfWs.readyState = 1; // OPEN
                selfWs._dispatch("open", { type: "open" });
            }, 0);
            return;
        }
        return arguments.length > 1 && arguments[1] !== undefined
            ? new NativeWebSocket(url, arguments[1])
            : new NativeWebSocket(url);
    }

    // Emscripten `SOCKFS.poll` inspects `dest.socket.readyState === dest.socket.OPEN`
    // on the instance prototype, not only on the constructor.
    Object.assign(LocalNetWS.prototype, {
        CONNECTING: 0,
        OPEN: 1,
        CLOSING: 2,
        CLOSED: 3,
        addEventListener(type, fn) {
            if (this._listeners && this._listeners[type]) {
                this._listeners[type].push(fn);
            }
        },
        removeEventListener(type, fn) {
            if (this._listeners && this._listeners[type]) {
                this._listeners[type] = this._listeners[type].filter((f) => f !== fn);
            }
        },
        _dispatch(type, ev) {
            const prop = this["on" + type];
            if (typeof prop === "function") {
                try {
                    prop.call(this, ev);
                } catch (_) {}
            }
            const list = this._listeners && this._listeners[type];
            if (list) {
                for (const fn of list) {
                    try {
                        fn.call(this, ev);
                    } catch (_) {}
                }
            }
        },
        send(data) {
            if (this.readyState !== 1) return;
            const chunk =
                data instanceof ArrayBuffer
                    ? new Uint8Array(data)
                    : ArrayBuffer.isView(data)
                    ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
                    : new Uint8Array(0);
            if (chunk.byteLength === 0) return;

            const merged = new Uint8Array(this._rxStream.byteLength + chunk.byteLength);
            merged.set(this._rxStream, 0);
            merged.set(chunk, this._rxStream.byteLength);
            let off = 0;
            while (off + 4 <= merged.byteLength) {
                const frameLen =
                    ((merged[off] << 24) |
                        (merged[off + 1] << 16) |
                        (merged[off + 2] << 8) |
                        merged[off + 3]) >>>
                    0;
                if (frameLen > 65536) {
                    off = merged.byteLength;
                    break;
                }
                if (off + 4 + frameLen > merged.byteLength) break;
                const ethFrame = merged.subarray(off + 4, off + 4 + frameLen);
                bridge.handleGuestEthernet(ethFrame);
                off += 4 + frameLen;
            }
            this._rxStream = off < merged.byteLength ? merged.slice(off) : new Uint8Array(0);
        },
        close() {
            if (this.readyState === 3) return;
            this.readyState = 3; // CLOSED
            this._dispatch("close", { type: "close", code: 1000, reason: "" });
        },
    });
    Object.assign(LocalNetWS, { CONNECTING: 0, OPEN: 1, CLOSING: 2, CLOSED: 3 });
    globalScope.WebSocket = LocalNetWS;
}

// ============================================================================
// VM Boot & Command Handlers
// ============================================================================

async function handleBoot(msg) {
    const bootEpoch = msg.bootEpoch;
    const cfg = msg.config || {};
    currentBootEpoch = bootEpoch;
    bootGuestReadySeen = false;
    activeConfig = cfg;
    if (idleTrimTimer !== null) {
        clearTimeout(idleTrimTimer);
        idleTrimTimer = null;
    }
    rxLen = 0;
    ptyRxQueue.length = 0;
    ptyRxOffset = 0;
    activeToolPorts.clear();

    if (!globalScope.crossOriginIsolated || typeof SharedArrayBuffer === "undefined") {
        throw new Error(
            "64-bit x86_64 Linux VM requires Cross-Origin Isolation (SharedArrayBuffer)"
        );
    }

    const diskInit = await initDiskWorkerAndSab(cfg, bootEpoch);
    let legacyRootSnap = [];
    let legacyWsSnap = [];
    if (diskInit.hasLegacyData) {
        await initOpfsHandles(cfg.opfsRootDir);
        const legacyBudget = { remaining: 32 * 1024 * 1024, maxFile: 16 * 1024 * 1024 };
        if (opfsLinuxHome) {
            legacyRootSnap = await snapshotOpfsTree(opfsLinuxHome, "", legacyBudget);
        }
        if (opfsWorkspacesRoot) {
            legacyWsSnap = await snapshotOpfsTree(opfsWorkspacesRoot, "", legacyBudget);
        }
    }

    if (!cfg.qemuJsUrl || !cfg.qemuWasmUrl || !cfg.bzimageUrl || !cfg.initrdUrl) {
        throw new Error("Missing required QEMU x86_64 asset URLs in WasmTerminalOptions");
    }

    const cfgSizes = (cfg.assetSizes && typeof cfg.assetSizes === "object") ? cfg.assetSizes : {};
    const romEntries = [
        ["bios-256k.bin", cfg.biosUrl, Number(cfgSizes.bios) || 262144],
        ["vgabios-stdvga.bin", cfg.vgaBiosUrl, Number(cfgSizes.vgaBios) || 39424],
        ["kvmvapic.bin", cfg.kvmVapicUrl, Number(cfgSizes.kvmVapic) || 9216],
        ["linuxboot_dma.bin", cfg.linuxbootDmaUrl, Number(cfgSizes.linuxbootDma) || 1536],
        ["efi-virtio.rom", cfg.efiVirtioUrl, Number(cfgSizes.efiVirtio) || 160768],
    ];
    for (const [name, url] of romEntries) {
        if (!url) {
            throw new Error(`Missing PC-BIOS ROM URL for ${name}`);
        }
    }

    const trackedFetches = new Map();
    let lastProgressAt = 0;
    const registerFetch = (id, fallbackBytes) => {
        trackedFetches.set(id, { loaded: 0, total: Math.max(0, fallbackBytes || 0) });
    };
    const emitAggregateDownload = (force) => {
        const now = typeof performance !== "undefined" ? performance.now() : Date.now();
        if (!force && now - lastProgressAt < 100) return;
        lastProgressAt = now;
        let loadedBytes = 0;
        let totalBytes = 0;
        for (const item of trackedFetches.values()) {
            loadedBytes += item.loaded;
            totalBytes += Math.max(item.total, item.loaded);
        }
        postBootProgress(bootEpoch, "downloading_assets", loadedBytes, totalBytes, {
            loadedBytes,
            totalBytes,
        });
    };
    const trackedFetch = (id, url, fallbackBytes) => {
        registerFetch(id, fallbackBytes);
        return fetchBinaryAssetWithProgress(url, fallbackBytes, (loaded, total) => {
            trackedFetches.set(id, { loaded, total });
            emitAggregateDownload(false);
        });
    };

    const bzImageFallback = Number(cfgSizes.bzimage) || 4805632;
    const initrdFallback = Number(cfgSizes.initrd) || 12749496;
    const qemuWasmFallback = Number(cfgSizes.qemuWasm) || 11646858;
    const dlBashFallback = Number(cfgSizes.dlBash) || 0;

    for (const [name, , sz] of romEntries) registerFetch(name, sz);
    registerFetch("bzImage", bzImageFallback);
    registerFetch("initrd", initrdFallback);
    registerFetch("qemuWasm", qemuWasmFallback);
    if (cfg.dlBashUrl) registerFetch("dlBash", dlBashFallback);
    emitAggregateDownload(true);

    const [romBuffers, bzImageBuf, initrdCompressed, qemuWasmBuf, dlBashRaw] = await Promise.all([
        Promise.all(
            romEntries.map(async ([name, url, sz]) => [name, await trackedFetch(name, url, sz)])
        ),
        trackedFetch("bzImage", cfg.bzimageUrl, bzImageFallback),
        trackedFetch("initrd", cfg.initrdUrl, initrdFallback),
        trackedFetch("qemuWasm", cfg.qemuWasmUrl, qemuWasmFallback),
        cfg.dlBashUrl
            ? trackedFetch("dlBash", cfg.dlBashUrl, dlBashFallback)
            : Promise.resolve(null),
    ]);
    emitAggregateDownload(true);

    postBootProgress(bootEpoch, "decompressing_image", 10, 100);
    const [initrdBuf, dlBashBuf] = await Promise.all([
        decompressIfNeeded(initrdCompressed, cfg.fzstdUrl),
        dlBashRaw ? decompressIfNeeded(dlBashRaw, cfg.fzstdUrl) : Promise.resolve(null),
    ]);
    postBootProgress(bootEpoch, "decompressing_image", 100, 100);

    const requestedMem = Math.min(
        2047,
        Number.isInteger(cfg.memoryMiB) && cfg.memoryMiB > 0 ? cfg.memoryMiB : 2047
    );
    postBootProgress(bootEpoch, "starting_vm", 15, 100, { memoryMiB: requestedMem });

    if (networkBridge) {
        networkBridge.close();
    }
    networkBridge = new WispNetworkBridge(cfg.networkRelayUrl || null);
    installLocalNetWebSocketInterceptor(networkBridge);

    // `?nogc=1` disables Bootbox's iPad WebKit GC-nudge 4 GiB Memory probe loop.
    const qemuJsUrlWithNoGc = appendQueryParam(cfg.qemuJsUrl, "nogc", "1");
    const qemuModule = await import(qemuJsUrlWithNoGc);
    const initQemu = qemuModule.default || qemuModule;
    if (typeof initQemu !== "function") {
        throw new Error("QEMU WASM loader module did not export a default initializer");
    }

    const smpArg = String(Number.isInteger(cfg.cpuCores) && cfg.cpuCores > 0 ? cfg.cpuCores : 2);
    const cpuModelArg =
        typeof cfg.cpuFlags === "string" && cfg.cpuFlags.length > 0
            ? cfg.cpuFlags
            : "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt,+aes,+pclmulqdq,+cx16,+rdrand,+bmi1,+bmi2,+erms";
    const defaultChain = wasmTailCallsSupported() ? "chain=1" : "chain=2";
    const ua = (globalScope.navigator && globalScope.navigator.userAgent) || "";
    const isWebKit = /AppleWebKit/i.test(ua) && !/Chrome|Chromium|Edg|Firefox/i.test(ua);
    const defaultTuneLines = [
        "max=40000",
        defaultChain,
        "tsc=1",
        "fasttci=1",
        "lazywasm=1",
        "hotshare=1",
        "gflush=4",
        "tlbmin=10",
        "tlbgrow=13",
        "deoptfast=1",
        "lddeopt=1",
        "hammock=1",
        "xmmcache=31",
    ];
    if (isWebKit) {
        defaultTuneLines.push("share=1", "gcmem=300");
    }
    const tuneLines = Array.isArray(cfg.tuneLines) && cfg.tuneLines.length > 0
        ? cfg.tuneLines
        : defaultTuneLines;
    const tuneText = tuneLines.join("\n") + "\n";

    const qemuArgs = [
        "-object",
        "main-loop,id=mainloop0,thread-pool-max=4",
        "-nographic",
        "-cpu",
        cpuModelArg,
        "-m",
        `${requestedMem}M`,
        "-accel",
        "tcg,tb-size=256,thread=multi",
        "-smp",
        smpArg,
        "-L",
        "/pack/",
        "-kernel",
        "/pack/bzImage",
        "-initrd",
        "/pack/initrd.img",
        "-append",
        "quiet loglevel=3 console=ttyS0,115200n8 lpj=1000000 nohz=on preempt=none tsc=reliable no_timer_check random.trust_cpu=on rdinit=/init",
        "-virtfs",
        "local,path=/host9p,mount_tag=host9p,security_model=passthrough,id=host9p",
        "-netdev",
        "socket,id=vmnic,connect=127.0.0.1:7002",
        "-device",
        "virtio-net-pci,netdev=vmnic,mac=02:00:00:00:00:01,romfile=",
    ];
    if (diskInit.ready) {
        qemuArgs.push(
            "-drive",
            "file=/disks/ssd.img,format=raw,if=none,id=vd0,cache=writeback",
            "-device",
            "virtio-blk-pci,drive=vd0,romfile=",
            "-drive",
            "file=/disks/swap.img,format=raw,if=none,id=vd1,cache=writeback",
            "-device",
            "virtio-blk-pci,drive=vd1,romfile="
        );
    }

    const OOM_RE = /out of memory|cannot allocate|cannot set up guest memory|could not allocate|WebAssembly\.Memory|Aborted\(OOM\)|enomem/i;
    let lastQemuErrLine = "";
    let oomDetected = false;
    let terminalErrorNotified = false;

    const notifyOomRetry = (detail) => {
        if (bootEpoch !== currentBootEpoch || terminalErrorNotified) return;
        oomDetected = true;
        terminalErrorNotified = true;
        postToHost({
            type: "vm_oom_retry",
            bootEpoch,
            failedMemoryMiB: requestedMem,
            detail: String(detail || "Out of memory"),
        });
    };

    const modArg = {
        mainScriptUrlOrBlob: qemuJsUrlWithNoGc,
        wasmBinary: new Uint8Array(qemuWasmBuf),
        locateFile(path) {
            if (path.endsWith(".wasm")) {
                return globalScope.location
                    ? new URL(cfg.qemuWasmUrl, globalScope.location.href).toString()
                    : cfg.qemuWasmUrl;
            }
            return new URL(path, qemuJsUrlWithNoGc).toString();
        },
        pty: customPty,
        print(text) {
            console.log("[qemu]", text);
        },
        printErr(text) {
            console.warn("[qemu:err]", text);
            lastQemuErrLine = String(text || "");
            if (
                bootEpoch === currentBootEpoch &&
                !bootGuestReadySeen &&
                !terminalErrorNotified &&
                OOM_RE.test(lastQemuErrLine)
            ) {
                notifyOomRetry(lastQemuErrLine);
            }
        },
        onAbort(what) {
            const txt = String(what || lastQemuErrLine || "QEMU aborted");
            if (bootEpoch !== currentBootEpoch || terminalErrorNotified) return;
            if (!bootGuestReadySeen && (oomDetected || OOM_RE.test(txt))) {
                notifyOomRetry(txt);
            } else {
                terminalErrorNotified = true;
                postToHost({
                    type: bootGuestReadySeen ? "vm_fault" : "vm_boot_error",
                    bootEpoch,
                    error: txt,
                });
            }
        },
        onExit(code) {
            if (code === 0 || bootEpoch !== currentBootEpoch || terminalErrorNotified) return;
            const txt = lastQemuErrLine || `QEMU exited with code ${code}`;
            if (!bootGuestReadySeen && (oomDetected || OOM_RE.test(txt))) {
                notifyOomRetry(txt);
            } else {
                terminalErrorNotified = true;
                postToHost({
                    type: bootGuestReadySeen ? "vm_fault" : "vm_boot_error",
                    bootEpoch,
                    error: txt,
                });
            }
        },
        preRun: [
            function (mod) {
                const FS = mod.FS;
                qemuFS = FS;
                postBootProgress(bootEpoch, "starting_vm", 60, 100, { memoryMiB: requestedMem });
                writeMemfsFile(FS, "/bootbox-tune", textEncoder.encode(tuneText), 0o644);
                ensureMemfsDir(FS, "/pack", 0o755);
                for (const [name, buf] of romBuffers) {
                    writeMemfsFile(FS, `/pack/${name}`, new Uint8Array(buf), 0o644);
                }
                writeMemfsFile(FS, "/pack/bzImage", new Uint8Array(bzImageBuf), 0o644);
                writeMemfsFile(FS, "/pack/initrd.img", new Uint8Array(initrdBuf), 0o644);

                if (diskInit.ready) {
                    mountOpfsBlockDevices(FS);
                }

                ensureMemfsDir(FS, "/host9p", 0o755);
                ensureMemfsDir(FS, "/host9p/dl-port", 0o755);
                if (dlBashBuf) {
                    ensureMemfsDir(FS, "/host9p/dl-bin", 0o755);
                    writeMemfsFile(FS, "/host9p/dl-bin/dl-bash", new Uint8Array(dlBashBuf), 0o755);
                }
                if (legacyRootSnap.length > 0 || legacyWsSnap.length > 0) {
                    ensureMemfsDir(FS, "/host9p/legacy-migrate", 0o755);
                    if (legacyRootSnap.length > 0) {
                        populateMemfsFromSnapshot(FS, "/host9p/legacy-migrate/root", legacyRootSnap);
                    }
                    if (legacyWsSnap.length > 0) {
                        populateMemfsFromSnapshot(FS, "/host9p/legacy-migrate/workspaces", legacyWsSnap);
                    }
                }
                installMemfsHooks(FS);
                installTtyPollOverride(mod);
            },
        ],
        arguments: qemuArgs,
    };

    let instance = null;
    try {
        instance = await initQemu(modArg);
    } catch (err) {
        const text = err && err.message ? err.message : String(err);
        if (err instanceof RangeError || OOM_RE.test(text)) {
            notifyOomRetry(text);
            return;
        }
        if (terminalErrorNotified) {
            return;
        }
        throw err;
    }

    if (terminalErrorNotified || bootEpoch !== currentBootEpoch) {
        return;
    }

    actualBootMemoryMiB = requestedMem;
    qemuInstance = instance;
    if (instance.FS && !qemuFS) {
        qemuFS = instance.FS;
    }
    installTtyPollOverride(instance);

    postBootProgress(bootEpoch, "starting_vm", 100, 100, { memoryMiB: requestedMem });
    postToHost({
        type: "vm_loaded",
        bootEpoch,
        arch: "x86_64",
        snapshotRestored: false,
        actualMemoryMiB: actualBootMemoryMiB,
        ssdBacked: diskInit.ready,
        storageStats: snapshotStorageStats(),
    });
}

async function handleSwitchWorkspace(msg) {
    if (msg.bootEpoch !== currentBootEpoch || !qemuFS) {
        postToHost({
            type: "workspace_switched",
            bootEpoch: msg.bootEpoch,
            reqId: msg.reqId,
            ok: false,
            error: "VM is not booted",
        });
        return;
    }
    await opfsSyncQueue;
    const FS = qemuFS;
    const wsName = String(msg.workspaceDir || "default");
    const homeRel = parseGuestHomeRel(wsName);

    suppressOpfsMirror = true;
    try {
        if (homeRel !== null) {
            const targetGuestPath = homeRel ? `/root/${homeRel}` : "/root";
            const hostTarget = homeRel ? `/host9p/root/${homeRel}` : "/host9p/root";
            ensureMemfsDir(FS, hostTarget, 0o755);
            if (activeWorkspaceName !== wsName) {
                removeMemfsEntry(FS, "/host9p/workspace");
                FS.symlink(targetGuestPath, "/host9p/workspace");
                activeWorkspaceHandle = null;
                if (opfsLinuxHome && homeRel) {
                    await persistOpfsDir(opfsLinuxHome, homeRel);
                }
                activeWorkspaceName = wsName;
            }
        } else {
            if (activeWorkspaceName !== wsName) {
                let wsIsDir = false;
                try {
                    const st = FS.lstat("/host9p/workspace");
                    wsIsDir = (st.mode & S_IFMT) === S_IFDIR;
                } catch (_) {}
                if (wsIsDir) {
                    clearMemfsChildren(FS, "/host9p/workspace");
                } else {
                    removeMemfsEntry(FS, "/host9p/workspace");
                    FS.mkdir("/host9p/workspace", 0o755);
                }
                if (opfsWorkspacesRoot) {
                    activeWorkspaceHandle = await opfsWorkspacesRoot.getDirectoryHandle(wsName, {
                        create: true,
                    });
                    const snap = await snapshotOpfsTree(activeWorkspaceHandle);
                    populateMemfsFromSnapshot(FS, "/host9p/workspace", snap);
                } else {
                    activeWorkspaceHandle = null;
                }
                activeWorkspaceName = wsName;
            }
        }
    } finally {
        suppressOpfsMirror = false;
    }

    postToHost({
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
    const host9pPath =
        homeRel !== null
            ? `${homeRel ? `/host9p/root/${homeRel}` : "/host9p/root"}/${normRel}`
            : `/host9p/workspace/${normRel}`;
    const canFallbackMemfs = Boolean(qemuFS && (homeRel !== null || wsName === activeWorkspaceName));
    const skipOpfs = canFallbackMemfs && unsyncedOpfsPaths.has(dirtyKey);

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
            const fh = await dir.getFileHandle(leaf, { create: false });
            const rawBytes = await readOpfsFileBytes(fh);
            const copy = rawBytes.slice();
            postToHost(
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
        } catch (err) {
            if (!canFallbackMemfs) {
                postToHost({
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

    if (canFallbackMemfs) {
        try {
            const raw = qemuFS.readFile(host9pPath);
            const copy = raw.slice();
            postToHost(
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
        } catch (_) {}
    }

    postToHost({
        type: "workspace_file",
        bootEpoch: msg.bootEpoch,
        reqId: msg.reqId,
        ok: false,
        error: "File not found in workspace",
    });
}

async function handleListHomeDirs(msg) {
    const reqId = msg.reqId;
    const parts = validateHomeRelSubpath(msg.relPath, false);
    if (parts === null) {
        postToHost({ type: "home_dirs", reqId, ok: false, error: "Invalid guest directory" });
        return;
    }
    try {
        await initOpfsHandles(msg.opfsRootDir);
        await opfsSyncQueue;
        if (qemuFS) {
            const targetPath = parts.length > 0 ? `/host9p/root/${parts.join("/")}` : "/host9p/root";
            const dirs = [];
            for (const entryName of qemuFS.readdir(targetPath)) {
                if (
                    entryName === "." ||
                    entryName === ".." ||
                    entryName.includes("/") ||
                    entryName.includes(":") ||
                    entryName.includes("\0")
                ) {
                    continue;
                }
                try {
                    const st = qemuFS.stat(`${targetPath}/${entryName}`);
                    if ((st.mode & S_IFMT) === S_IFDIR) {
                        dirs.push(entryName);
                    }
                } catch (_) {}
            }
            dirs.sort();
            postToHost({ type: "home_dirs", reqId, ok: true, dirs });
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
            postToHost({ type: "home_dirs", reqId, ok: true, dirs });
            return;
        }
        postToHost({
            type: "home_dirs",
            reqId,
            ok: false,
            error: "Guest filesystem is unavailable",
        });
    } catch (err) {
        postToHost({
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
        postToHost({ type: "home_dir_created", reqId, ok: false, error: "Invalid directory name" });
        return;
    }
    const leaf = parts[parts.length - 1];
    const parentParts = parts.slice(0, -1);
    try {
        await initOpfsHandles(msg.opfsRootDir);
        await opfsSyncQueue;
        if (qemuFS) {
            const fullPath = `/host9p/root/${parts.join("/")}`;
            const parentPath =
                parentParts.length > 0 ? `/host9p/root/${parentParts.join("/")}` : "/host9p/root";
            if (!qemuFS.analyzePath(parentPath).exists) {
                postToHost({
                    type: "home_dir_created",
                    reqId,
                    ok: false,
                    error: "Parent directory not found",
                });
                return;
            }
            if (qemuFS.analyzePath(fullPath).exists) {
                postToHost({
                    type: "home_dir_created",
                    reqId,
                    ok: false,
                    error: "Directory already exists",
                });
                return;
            }
            suppressOpfsMirror = true;
            try {
                qemuFS.mkdir(fullPath, 0o755);
            } finally {
                suppressOpfsMirror = false;
            }
            if (opfsLinuxHome) {
                await persistOpfsDir(opfsLinuxHome, parts.join("/"));
            }
            postToHost({ type: "home_dir_created", reqId, ok: true });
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
                postToHost({
                    type: "home_dir_created",
                    reqId,
                    ok: false,
                    error: "Directory already exists",
                });
                return;
            }
            await dir.getDirectoryHandle(leaf, { create: true });
            postToHost({ type: "home_dir_created", reqId, ok: true });
            return;
        }
        postToHost({
            type: "home_dir_created",
            reqId,
            ok: false,
            error: "Guest filesystem is unavailable",
        });
    } catch (err) {
        postToHost({
            type: "home_dir_created",
            reqId,
            ok: false,
            error: err && err.message ? err.message : String(err),
        });
    }
}

function handlePortOpen(msg) {
    if (msg.bootEpoch !== currentBootEpoch || !qemuFS) return;
    const FS = qemuFS;
    const token = String(msg.token);
    const portBase = `/host9p/dl-port/${token}`;
    suppressOpfsMirror = true;
    try {
        ensureMemfsDir(FS, portBase, 0o755);
        ensureMemfsDir(FS, `${portBase}/bin`, 0o755);
        writeMemfsFile(FS, `${portBase}/requests`, new Uint8Array(0), 0o600);
        writeMemfsFile(FS, `${portBase}/responses`, new Uint8Array(0), 0o600);
        const commands = Array.isArray(msg.commands) ? msg.commands : [];
        for (const cmd of commands) {
            if (typeof cmd === "string" && cmd.length > 0 && !cmd.includes("/")) {
                const linkPath = `${portBase}/bin/${cmd}`;
                if (!FS.analyzePath(linkPath).exists) {
                    FS.symlink("/dl-bin/dl-bash", linkPath);
                }
            }
        }
        activeToolPorts.set(token, { requestsOffset: 0 });
    } finally {
        suppressOpfsMirror = false;
    }
}

function handlePortResponse(msg) {
    if (msg.bootEpoch !== currentBootEpoch || !qemuFS) return;
    const FS = qemuFS;
    const token = String(msg.token);
    if (!activeToolPorts.has(token)) return;
    const respPath = `/host9p/dl-port/${token}/responses`;
    const lineText = String(msg.line).endsWith("\n") ? String(msg.line) : `${msg.line}\n`;
    const encoded = textEncoder.encode(lineText);
    suppressOpfsMirror = true;
    try {
        let existing = new Uint8Array(0);
        try {
            existing = FS.readFile(respPath);
        } catch (_) {}
        const combined = new Uint8Array(existing.byteLength + encoded.byteLength);
        combined.set(existing, 0);
        combined.set(encoded, existing.byteLength);
        FS.writeFile(respPath, combined, { mode: 0o600 });
    } finally {
        suppressOpfsMirror = false;
    }
}

function handlePortClose(msg) {
    if (msg.bootEpoch !== currentBootEpoch || !qemuFS) return;
    const token = String(msg.token);
    activeToolPorts.delete(token);
    suppressOpfsMirror = true;
    try {
        removeMemfsEntry(qemuFS, `/host9p/dl-port/${token}`);
    } finally {
        suppressOpfsMirror = false;
    }
}

let workerCmdQueue = Promise.resolve();

function handleHostMessage(msg) {
    if (!msg || typeof msg.op !== "string") return;

    if (msg.op === "list_home_dirs") {
        void handleListHomeDirs(msg);
        return;
    }
    if (msg.op === "create_home_dir") {
        void handleCreateHomeDir(msg);
        return;
    }

    if (msg.op === "get_storage_stats") {
        postStorageStats();
        return;
    }

    if (msg.op === "mark_ssd_verified") {
        if (diskWorker && msg.bootEpoch === currentBootEpoch) {
            diskWorker.postMessage({ op: "mark_verified" });
        }
        return;
    }

    if (msg.op === "schedule_idle_trim_ping") {
        if (idleTrimTimer !== null) {
            clearTimeout(idleTrimTimer);
            idleTrimTimer = null;
        }
        const delayMs = Math.max(250, Number(msg.delayMs) || 1000);
        const epoch = msg.bootEpoch;
        idleTrimTimer = setTimeout(() => {
            idleTrimTimer = null;
            if (epoch === currentBootEpoch) {
                postToHost({ type: "idle_trim_tick", bootEpoch: epoch });
            }
        }, delayMs);
        return;
    }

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
                case "flush_storage":
                    if (diskCtrl) {
                        diskSabCall(DOP_FLUSH, 0, 0, 0);
                        postStorageStats();
                    }
                    break;
                case "flush_after_trim":
                    if (diskCtrl) {
                        diskSabCall(DOP_TRIM_COMPLETE, 0, 0, 0);
                        postStorageStats();
                    }
                    break;
                case "guest_frame":
                    if (msg.bootEpoch === currentBootEpoch && msg.frame) {
                        const bytes =
                            msg.frame instanceof Uint8Array
                                ? msg.frame
                                : new Uint8Array(msg.frame);
                        sendGuestSerialBytes(bytes);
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
            console.error("[dl-vm-worker] Error handling op", msg.op, err);
            postToHost({
                type: msg.op === "boot" ? "vm_boot_error" : "vm_fault",
                bootEpoch: msg.bootEpoch || currentBootEpoch,
                error: detail,
            });
        }
    });
}

function attachHostPort(port) {
    hostPort = port;
    port.onmessage = (event) => handleHostMessage(event.data);
    if (typeof port.start === "function") {
        port.start();
    }
}

if (typeof window !== "undefined") {
    globalScope.__DL_ATTACH_HOST_PORT__ = attachHostPort;
    if (typeof globalScope.__DL_TAKE_PENDING_PORT__ === "function") {
        const pending = globalScope.__DL_TAKE_PENDING_PORT__();
        if (pending) attachHostPort(pending);
    }
} else {
    self.onmessage = (event) => handleHostMessage(event.data);
}

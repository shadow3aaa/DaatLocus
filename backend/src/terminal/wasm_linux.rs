//! Dedicated Web Worker (with hidden-iframe fallback) `qemu-system-x86_64.wasm` Linux
//! terminal runtime (`DL.Terminal` `HostPlatform.wasm`).
//!
//! Formal contract mapping (`backend/lean/DL/Terminal.lean`):
//! - `wasmGuestArch` (`"x86_64"`), `wasmGuestCpuCores` (`2`),
//!   `wasmGuestMemoryMiB` (`2047`), `wasmGuestMinMemoryMiB` (`512`),
//!   `wasmGuestSwapMiB` (`2048`), `wasmGuestZramEnabled` (`false`),
//!   `wasmGuestDiskGiB` (`32`), `wasmGuestDiskChunkMiB` (`2`),
//!   `wasmTrimMinWrittenMiB` (`64`), `wasmTrimIdleSecs` (`30`),
//!   `wasmTrimCooldownSecs` (`60`), and `wasmAutoTrimDue`.
//! - `wasmWorkspaceMount` (`"/workspace"`): active Session directory symlinked on
//!   the persistent 32 GiB sparse OPFS `ext4` virtual SSD (`/dev/vda`).
//! - `guestHome` (`"/root"`) and `guestRootId` (`0`): persistent guest home on the
//!   virtual SSD, verified for virtual UID/GID `0` before enabling launches.
//! - `wasmIsolationReady`, `wasmGuestLaunch`, and `WasmGuestAssumptions` (`isolationWitness`,
//!   `bootWitness`): `worker_booted` becomes `true` if and only if Cross-Origin Isolation
//!   is active (`SharedArrayBuffer` available) and the startup probe establishes all six
//!   conjuncts: `arch_x86_64 && workspace_mounted && shell_responsive && exit_framed &&
//!   ssd_mounted && trim_supported`.
//! - `selectWasmNetworkRelay`: bridges guest `virtio-net-pci` via WISP v1 relay when
//!   enabled (defaulting to `DEFAULT_WASM_NETWORK_RELAY_URL`) and disables outbound relay
//!   when `network_enabled == false`.
//! - `PlatformAssumptions`: 16-handle multiplexed binary framing over `/dev/ttyS0`
//!   (`dl-guestd`) providing independent anonymous pipes (`tty = false`) and real
//!   Linux kernel Unix98 PTYs (`tty = true`), immediate `TAG_OUTPUT` relay, cooked
//!   `n_tty` input acknowledgement, EOF-before-`TAG_EXIT` draining, and zero-fork
//!   control RPCs (`TAG_TRIM_FS`, `TAG_SWITCH_WORKSPACE`, `TAG_LIST_DIRS`,
//!   `TAG_MKDIR`, `TAG_READ_FILE`).
//! - `ArchiveAssumptions` (`noChildAccess`): captured output streams reside strictly
//!   in host WASM memory (`HostMemorySpool`), unreachable from the guest VM.
//! - `(generation, core, actor, boot_epoch)` fencing: revoking a handle or rebooting
//!   the coordinator sends `TAG_KILL` (`kill(-pgid, SIGKILL)`), tears down any launch-scoped
//!   `/dl-port/<token>`, terminates the Dedicated Worker (or detaches fallback iframe)
//!   to destroy all `em-pthread` workers, and drops late frames from superseded epochs.

#![cfg(target_family = "wasm")]

use super::{
    Owner, TerminalOutput, TerminalOutputPage, TerminalStatus, WasmBootProgress, WasmBootStage,
    wasm_boot_percent,
};
use crate::kernel::{Actor, Outcome, Request};
use crate::time_port::{Duration, Instant};
use anyhow::{Context, Result, bail, ensure};
use daat_locus_bash::{
    CommandPath,
    tool_port::{Frame as ToolPortFrame, Reply as ToolPortReply},
};
use serde::Serialize;
use serde_json::json;
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use uuid::Builder;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};

/// `DL.Terminal.wasmWorkspaceMount`
pub const WASM_WORKSPACE_MOUNT: &str = "/workspace";
/// `DL.Terminal.wasmGuestArch`
pub const WASM_GUEST_ARCH: &str = "x86_64";
/// `DL.Terminal.wasmGuestCpuCores`
pub const WASM_GUEST_CPU_CORES: usize = 2;
/// `DL.Terminal.wasmGuestMemoryMiB`
pub const WASM_GUEST_MEMORY_MIB: usize = 2047;
/// `DL.Terminal.wasmGuestMinMemoryMiB`
pub const WASM_GUEST_MIN_MEMORY_MIB: usize = 512;
/// `DL.Terminal.wasmGuestSwapMiB`
pub const WASM_GUEST_SWAP_MIB: usize = 2048;
/// `DL.Terminal.wasmGuestZramEnabled`
pub const WASM_GUEST_ZRAM_ENABLED: bool = false;
/// `DL.Terminal.wasmGuestDiskGiB`
pub const WASM_GUEST_DISK_GIB: u64 = 32;
/// `DL.Terminal.wasmGuestDiskChunkMiB`
pub const WASM_GUEST_DISK_CHUNK_MIB: u64 = 2;
/// `DL.Terminal.wasmTrimMinWrittenMiB`
pub const WASM_TRIM_MIN_WRITTEN_MIB: u64 = 64;
/// `DL.Terminal.wasmTrimIdleSecs`
pub const WASM_TRIM_IDLE_SECS: u64 = 30;
/// `DL.Terminal.wasmTrimCooldownSecs`
pub const WASM_TRIM_COOLDOWN_SECS: u64 = 60;
/// `DL.Terminal.guestHome`
pub const GUEST_HOME: &str = "/root";
/// `DL.Terminal.guestRootId`
pub const GUEST_ROOT_ID: u32 = 0;
/// Default stateless WISP v1 WebSocket relay for outbound guest TCP/DNS.
pub const DEFAULT_WASM_NETWORK_RELAY_URL: &str = "wss://dl-gateway.shadow3.work/_dl_wisp";

pub const MAX_HANDLES: usize = 16;
/// `DL.Terminal.pageBytes`
pub const PAGE_BYTES: usize = 16 * 1024;
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;
pub const MAX_INPUT_BYTES: usize = 8192;
/// `DL.Terminal.defaultWaitMillis`
pub const DEFAULT_WAIT_MS: u64 = 1000;
/// `DL.Terminal.maxWaitMillis`
pub const MAX_WAIT_MS: u64 = 5000;

const VM_BOOT_TIMEOUT: Duration = Duration::from_secs(240);
const STARTUP_PROBE_TIMEOUT: Duration = Duration::from_secs(180);
const PROBE_WORKSPACE_NAME: &str = "__dl_startup_probe__";
const PROBE_WIRE_HANDLE: u32 = 1;
const FIRST_USER_WIRE_HANDLE: u32 = 2;
const DEFAULT_GUEST_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

const MAGIC_0: u8 = 0xD1;
const MAGIC_1: u8 = 0x4C;
const FRAME_HEADER_LEN: usize = 11;

const TAG_SPAWN: u8 = 0x01;
const TAG_WRITE_STDIN: u8 = 0x02;
const TAG_KILL: u8 = 0x03;
const TAG_SYNC_FS: u8 = 0x04;
const TAG_PING: u8 = 0x05;
const TAG_TRIM_FS: u8 = 0x06;
const TAG_SWITCH_WORKSPACE: u8 = 0x07;
const TAG_LIST_DIRS: u8 = 0x08;
const TAG_MKDIR: u8 = 0x09;
const TAG_READ_FILE: u8 = 0x0A;

const TAG_READY: u8 = 0x80;
const TAG_SPAWN_ACK: u8 = 0x81;
const TAG_INPUT_ACK: u8 = 0x82;
const TAG_OUTPUT: u8 = 0x83;
const TAG_EXIT: u8 = 0x84;
const TAG_SYNC_ACK: u8 = 0x85;
const TAG_TRIM_ACK: u8 = 0x86;
const TAG_WORKSPACE_ACK: u8 = 0x87;
const TAG_DIRS_ACK: u8 = 0x88;
const TAG_MKDIR_ACK: u8 = 0x89;
const TAG_FILE_ACK: u8 = 0x8A;
const TAG_BOOT_STAGE: u8 = 0x8B;

/// `DL.Terminal.wasmMemoryFallbackTier`
pub const fn wasm_memory_fallback_tier(current_mib: usize) -> Option<usize> {
    if current_mib > 1024 {
        Some(1024)
    } else if current_mib > WASM_GUEST_MIN_MEMORY_MIB {
        Some(WASM_GUEST_MIN_MEMORY_MIB)
    } else {
        None
    }
}

/// `DL.Terminal.wasmAutoTrimDue`
pub const fn wasm_auto_trim_due(
    booted: bool,
    active_handles: usize,
    written_mib: u64,
    idle_secs: u64,
    since_last_trim_secs: u64,
) -> bool {
    booted
        && active_handles == 0
        && written_mib >= WASM_TRIM_MIN_WRITTEN_MIB
        && idle_secs >= WASM_TRIM_IDLE_SECS
        && since_last_trim_secs >= WASM_TRIM_COOLDOWN_SECS
}

/// `DL.Terminal.wasmIsolationReady`
pub const fn wasm_isolation_ready(cross_origin_isolated: bool) -> bool {
    cross_origin_isolated
}

/// `DL.Terminal.wasmGuestLaunch`
pub const fn wasm_guest_launch(cross_origin_isolated: bool, worker_booted: bool) -> bool {
    wasm_isolation_ready(cross_origin_isolated) && worker_booted
}

/// `DL.Terminal.selectWasmNetworkRelay`
pub fn select_wasm_network_relay(
    enabled: bool,
    custom_relay: Option<&str>,
    default_relay: Option<&str>,
) -> Option<String> {
    if !enabled {
        None
    } else {
        match custom_relay {
            Some(url) if !url.is_empty() => Some(url.to_owned()),
            _ => default_relay.map(str::to_owned),
        }
    }
}

fn browser_cross_origin_isolated() -> bool {
    js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("crossOriginIsolated"))
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Concrete runtime witness for `DL.Terminal.WasmGuestAssumptions`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WasmGuestWitness {
    pub arch_x86_64: bool,
    pub workspace_mounted: bool,
    pub shell_responsive: bool,
    pub exit_framed: bool,
    pub ssd_mounted: bool,
    pub trim_supported: bool,
}

impl WasmGuestWitness {
    /// `WasmGuestAssumptions.bootWitness`: all 6 conjuncts must hold before
    /// `worker_booted` may claim `true`.
    pub const fn verified(&self) -> bool {
        self.arch_x86_64
            && self.workspace_mounted
            && self.shell_responsive
            && self.exit_framed
            && self.ssd_mounted
            && self.trim_supported
    }
}

/// `DL.Terminal.Exit` representation independent of native OS process handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestExit {
    Code(i32),
    Signal(i32),
}

/// Configuration for the 64-bit `x86_64` `qemu-system-x86_64.wasm` Linux VM.
#[derive(Clone, Debug)]
pub struct WasmTerminalOptions {
    pub vm_host_html_url: String,
    pub worker_script_url: String,
    pub opfs_disk_worker_url: Option<String>,
    pub qemu_js_url: String,
    pub qemu_wasm_url: String,
    pub fzstd_js_url: Option<String>,
    pub bios_url: Option<String>,
    pub vga_bios_url: Option<String>,
    pub kvm_vapic_url: Option<String>,
    pub linuxboot_dma_url: Option<String>,
    pub efi_virtio_url: Option<String>,
    pub bzimage_url: Option<String>,
    pub initrd_url: Option<String>,
    pub ssd_seed_url: Option<String>,
    pub dl_bash_url: Option<String>,
    pub network_enabled: bool,
    pub network_relay_url: Option<String>,
    pub opfs_root_dir: String,
    pub asset_sizes: BTreeMap<String, u64>,
}

impl Default for WasmTerminalOptions {
    fn default() -> Self {
        Self {
            vm_host_html_url: "./dl-vm-host.html".into(),
            worker_script_url: "./dl-vm-worker.js".into(),
            opfs_disk_worker_url: Some("./opfs-disk-worker.js".into()),
            qemu_js_url: "./linux/qemu-x86_64.js".into(),
            qemu_wasm_url: "./linux/qemu-system-x86_64.wasm".into(),
            fzstd_js_url: Some("./linux/fzstd.js".into()),
            bios_url: Some("./linux/bios-256k.bin".into()),
            vga_bios_url: Some("./linux/vgabios-stdvga.bin".into()),
            kvm_vapic_url: Some("./linux/kvmvapic.bin".into()),
            linuxboot_dma_url: Some("./linux/linuxboot_dma.bin".into()),
            efi_virtio_url: Some("./linux/efi-virtio.rom".into()),
            bzimage_url: Some("./linux/bzImage".into()),
            initrd_url: Some("./linux/initrd.img.zst".into()),
            ssd_seed_url: Some("./linux/ssd-seed.bin.zst".into()),
            dl_bash_url: None,
            network_enabled: true,
            network_relay_url: Some(DEFAULT_WASM_NETWORK_RELAY_URL.into()),
            opfs_root_dir: "daat-locus-v1".into(),
            asset_sizes: BTreeMap::new(),
        }
    }
}

/// Observable lifecycle state of the embedded 64-bit `x86_64` Linux VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WasmGuestState {
    Booting(WasmBootProgress),
    Probing(WasmBootProgress),
    Ready(WasmGuestWitness),
    Unavailable(String),
}

/// 4-tuple handle authority fence: `(generation, core, actor, boot_epoch)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HandleFence {
    pub generation: u64,
    pub core: Actor,
    pub actor: Actor,
    pub boot_epoch: u64,
}

impl HandleFence {
    fn matches_owner(self, owner: Owner, current_boot_epoch: u64) -> bool {
        self.generation == owner.generation
            && self.core == owner.core
            && self.actor == owner.actor
            && self.boot_epoch == current_boot_epoch
    }
}

// ============================================================================
// Host-Private Output Archive (`DL.Terminal.ArchiveAssumptions.noChildAccess`)
// ============================================================================

#[derive(Clone, Default)]
struct HostMemorySpool(Arc<Mutex<Vec<u8>>>);

struct Extent {
    start: u64,
    offset: usize,
    len: u64,
}

struct ArchiveStream {
    spool: HostMemorySpool,
    extents: Vec<Extent>,
    len: u64,
    missing: u64,
    error: Option<String>,
}

impl ArchiveStream {
    fn new(spool: HostMemorySpool) -> Self {
        Self {
            spool,
            extents: Vec::new(),
            len: 0,
            missing: 0,
            error: None,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.error.is_some() {
            self.missing = self.missing.saturating_add(bytes.len() as u64);
            return;
        }
        let mut guard = self.spool.0.lock().unwrap_or_else(|e| e.into_inner());
        let offset = guard.len();
        guard.extend_from_slice(bytes);
        let n = bytes.len() as u64;
        if let Some(last) = self
            .extents
            .last_mut()
            .filter(|last| last.offset + (last.len as usize) == offset)
        {
            last.len += n;
        } else {
            self.extents.push(Extent {
                start: self.len,
                offset,
                len: n,
            });
        }
        self.len += n;
    }

    fn read(&self, start: u64, end: u64) -> Vec<u8> {
        let mut out = vec![0_u8; (end - start) as usize];
        if start == end {
            return out;
        }
        let first = self.extents.partition_point(|e| e.start + e.len <= start);
        let guard = self.spool.0.lock().unwrap_or_else(|e| e.into_inner());
        for extent in &self.extents[first..] {
            if extent.start >= end {
                break;
            }
            let left = start.max(extent.start);
            let right = end.min(extent.start + extent.len);
            let src_start = extent.offset + (left - extent.start) as usize;
            let src_end = src_start + (right - left) as usize;
            let dst_start = (left - start) as usize;
            let dst_end = (right - start) as usize;
            out[dst_start..dst_end].copy_from_slice(&guard[src_start..src_end]);
        }
        out
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "error")]
enum InputStatus {
    Pending,
    Sent,
    Failed(String),
}

struct HandleLog {
    status: TerminalStatus,
    exit: Option<GuestExit>,
    stream: ArchiveStream,
    incomplete: bool,
    error: Option<String>,
    input: Option<InputStatus>,
    pending_input_seq: Option<u32>,
}

impl HandleLog {
    fn new(spool: HostMemorySpool) -> Self {
        Self {
            status: TerminalStatus::Starting,
            exit: None,
            stream: ArchiveStream::new(spool),
            incomplete: false,
            error: None,
            input: None,
            pending_input_seq: None,
        }
    }

    fn finished(&self) -> bool {
        matches!(self.status, TerminalStatus::Exited | TerminalStatus::Failed)
    }

    fn live(&self) -> bool {
        matches!(
            self.status,
            TerminalStatus::Starting | TerminalStatus::Running
        )
    }

    fn exit_fields(&self) -> (Option<i32>, Option<i32>) {
        match self.exit {
            Some(GuestExit::Code(code)) => (Some(code), None),
            Some(GuestExit::Signal(sig)) => (None, Some(sig)),
            None => (None, None),
        }
    }

    fn is_incomplete(&self) -> bool {
        self.incomplete || self.stream.error.is_some() || self.status == TerminalStatus::Draining
    }

    fn page(&self, id: &str, cursor: u64) -> Result<TerminalOutputPage> {
        let total = self.stream.len;
        ensure!(
            cursor <= total,
            "Terminal output cursor is beyond the recorded bytes"
        );
        let end = total.min(cursor.saturating_add(PAGE_BYTES as u64));
        let mut bytes = self.stream.read(cursor, end);
        // `DL.Terminal.nextTextCursor`: hold back any incomplete trailing UTF-8
        // codepoint for the next page so multi-byte characters never corrupt.
        if (end < total || !self.finished())
            && let Some(start) = (bytes.len().saturating_sub(3)..bytes.len())
                .rev()
                .find(|&i| bytes[i] & 0xc0 != 0x80)
            && std::str::from_utf8(&bytes[start..]).is_err_and(|e| e.error_len().is_none())
        {
            bytes.truncate(start);
        }
        let next = cursor + bytes.len() as u64;
        let (exit_code, signal) = self.exit_fields();
        Ok(TerminalOutputPage {
            output_id: id.into(),
            output: String::from_utf8_lossy(&bytes).into_owned(),
            output_cursor: cursor,
            next_output_cursor: next,
            output_bytes: total,
            has_more_output: next > cursor && next < total,
            state: self.status,
            exit_code,
            signal,
            output_incomplete: self.is_incomplete(),
            missing_output_bytes: self.stream.missing,
            output_error: self.stream.error.clone(),
            error: self.error.clone(),
        })
    }

    fn model_result(
        &self,
        session_id: &str,
        page: TerminalOutputPage,
        submitted_input: bool,
    ) -> Outcome {
        let mut reply = json!(page);
        if self.live() {
            reply["session_id"] = json!(session_id);
        }
        if let Some(input) = &self.input {
            reply["input"] = json!(input);
        }
        if self.status == TerminalStatus::Failed
            || (submitted_input && matches!(self.input, Some(InputStatus::Failed(_))))
        {
            Outcome::Failure(reply.to_string().into())
        } else {
            Outcome::Success(reply.to_string().into())
        }
    }
}

// ============================================================================
// `dl-guestd` Binary Framing Codec
// ============================================================================

fn build_frame(tag: u8, handle_id: u32, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.push(MAGIC_0);
    out.push(MAGIC_1);
    out.push(tag);
    out.extend_from_slice(&handle_id.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn encode_spawn_frame(
    wire_handle_id: u32,
    tty: bool,
    cols: u16,
    rows: u16,
    cwd: &str,
    argv: &[String],
    env: &[(String, String)],
) -> Result<Vec<u8>> {
    ensure!(
        cwd.len() <= u16::MAX as usize,
        "Working directory path too long"
    );
    ensure!(
        argv.len() <= u16::MAX as usize,
        "Too many command arguments"
    );
    ensure!(
        env.len() <= u16::MAX as usize,
        "Too many environment entries"
    );

    let mut payload = Vec::with_capacity(256);
    payload.push(u8::from(tty));
    payload.extend_from_slice(&cols.to_le_bytes());
    payload.extend_from_slice(&rows.to_le_bytes());
    payload.extend_from_slice(&(cwd.len() as u16).to_le_bytes());
    payload.extend_from_slice(cwd.as_bytes());

    payload.extend_from_slice(&(argv.len() as u16).to_le_bytes());
    for arg in argv {
        payload.extend_from_slice(&(arg.len() as u32).to_le_bytes());
        payload.extend_from_slice(arg.as_bytes());
    }

    payload.extend_from_slice(&(env.len() as u16).to_le_bytes());
    for (k, v) in env {
        let entry = format!("{k}={v}");
        payload.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        payload.extend_from_slice(entry.as_bytes());
    }
    ensure!(
        payload.len() <= 65536,
        "Encoded terminal launch frame exceeds 64 KiB wire ceiling"
    );
    Ok(build_frame(TAG_SPAWN, wire_handle_id, &payload))
}

fn encode_write_stdin_frame(wire_handle_id: u32, seq: u32, bytes: &[u8]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4 + bytes.len());
    payload.extend_from_slice(&seq.to_le_bytes());
    payload.extend_from_slice(bytes);
    build_frame(TAG_WRITE_STDIN, wire_handle_id, &payload)
}

fn encode_kill_frame(wire_handle_id: u32) -> Vec<u8> {
    build_frame(TAG_KILL, wire_handle_id, &[])
}

fn encode_sync_fs_frame(nonce: u32) -> Vec<u8> {
    build_frame(TAG_SYNC_FS, 0, &nonce.to_le_bytes())
}

fn encode_ping_frame(nonce: u32) -> Vec<u8> {
    build_frame(TAG_PING, 0, &nonce.to_le_bytes())
}

fn encode_trim_fs_frame(nonce: u32) -> Vec<u8> {
    build_frame(TAG_TRIM_FS, 0, &nonce.to_le_bytes())
}

fn encode_nonce_str_frame(tag: u8, nonce: u32, text: &str) -> Result<Vec<u8>> {
    ensure!(
        text.len() <= u16::MAX as usize && text.len() <= 768,
        "Control frame path exceeds guest limit"
    );
    let mut payload = Vec::with_capacity(6 + text.len());
    payload.extend_from_slice(&nonce.to_le_bytes());
    payload.extend_from_slice(&(text.len() as u16).to_le_bytes());
    payload.extend_from_slice(text.as_bytes());
    Ok(build_frame(tag, 0, &payload))
}

fn encode_switch_workspace_frame(nonce: u32, spec: &str) -> Result<Vec<u8>> {
    encode_nonce_str_frame(TAG_SWITCH_WORKSPACE, nonce, spec)
}

fn encode_list_dirs_frame(nonce: u32, rel: &str) -> Result<Vec<u8>> {
    encode_nonce_str_frame(TAG_LIST_DIRS, nonce, rel)
}

fn encode_mkdir_frame(nonce: u32, rel: &str) -> Result<Vec<u8>> {
    encode_nonce_str_frame(TAG_MKDIR, nonce, rel)
}

fn encode_read_file_frame(nonce: u32, drop_caches: bool, path: &str) -> Result<Vec<u8>> {
    ensure!(
        path.len() <= u16::MAX as usize && path.len() <= 768,
        "Read path exceeds guest limit"
    );
    let mut payload = Vec::with_capacity(7 + path.len());
    payload.extend_from_slice(&nonce.to_le_bytes());
    payload.push(u8::from(drop_caches));
    payload.extend_from_slice(&(path.len() as u16).to_le_bytes());
    payload.extend_from_slice(path.as_bytes());
    Ok(build_frame(TAG_READ_FILE, 0, &payload))
}

fn read_u32_le(bytes: &[u8]) -> Option<u32> {
    let arr: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

fn read_i32_le(bytes: &[u8]) -> Option<i32> {
    let arr: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    Some(i32::from_le_bytes(arr))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StorageStats {
    capacity_bytes: u64,
    allocated_bytes: u64,
    swap_capacity_bytes: u64,
    swap_allocated_bytes: u64,
    written_since_trim_mib: u64,
    total_trim_reclaimed_bytes: u64,
    total_flushed_bytes: u64,
    memory_mib: u64,
}

impl StorageStats {
    fn from_js(val: &JsValue) -> Option<Self> {
        if val.is_null() || val.is_undefined() {
            return None;
        }
        let get_u64 = |key: &str| -> u64 {
            js_sys::Reflect::get(val, &JsValue::from_str(key))
                .ok()
                .and_then(|v| v.as_f64())
                .filter(|n| *n >= 0.0 && n.is_finite())
                .map(|n| n as u64)
                .unwrap_or(0)
        };
        Some(Self {
            capacity_bytes: get_u64("capacityBytes"),
            allocated_bytes: get_u64("allocatedBytes"),
            swap_capacity_bytes: get_u64("swapCapacityBytes"),
            swap_allocated_bytes: get_u64("swapAllocatedBytes"),
            written_since_trim_mib: get_u64("writtenSinceTrimMiB"),
            total_trim_reclaimed_bytes: get_u64("totalTrimReclaimedBytes"),
            total_flushed_bytes: get_u64("totalFlushedBytes"),
            memory_mib: get_u64("memoryMiB"),
        })
    }
}

enum PendingHomeRpc {
    List { nonce: u32, rel_path: String },
    Mkdir { nonce: u32, rel_path: String },
}

// ============================================================================
// Worker Bridge & Startup Probe State Machine
// ============================================================================

pub struct WasmReplyFuture<T>(Arc<Mutex<(Option<Result<T>>, Option<std::task::Waker>)>>);

impl<T> WasmReplyFuture<T> {
    fn pending() -> (
        Self,
        Arc<Mutex<(Option<Result<T>>, Option<std::task::Waker>)>>,
    ) {
        let slot = Arc::new(Mutex::new((None, None)));
        (Self(Arc::clone(&slot)), slot)
    }

    fn failed(err: anyhow::Error) -> Self {
        Self(Arc::new(Mutex::new((Some(Err(err)), None))))
    }
}

impl<T> std::future::Future for WasmReplyFuture<T> {
    type Output = Result<T>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = guard.0.take() {
            std::task::Poll::Ready(value)
        } else {
            guard.1 = Some(cx.waker().clone());
            std::task::Poll::Pending
        }
    }
}

enum OutboundWorkerMsg {
    Boot {
        boot_epoch: u64,
        options: WasmTerminalOptions,
        memory_mib: usize,
        force_reseed: bool,
    },
    RespawnWorker {
        boot_epoch: u64,
        options: WasmTerminalOptions,
        memory_mib: usize,
        force_reseed: bool,
    },
    MarkSsdVerified {
        boot_epoch: u64,
    },
    GuestFrame {
        boot_epoch: u64,
        frame: Vec<u8>,
    },
    GetStorageStats {
        boot_epoch: u64,
    },
    FlushAfterTrim {
        boot_epoch: u64,
    },
    ScheduleIdleTrimTick {
        boot_epoch: u64,
        delay_ms: u64,
    },
    PortOpen {
        boot_epoch: u64,
        token: String,
        commands: Vec<String>,
    },
    PortResponse {
        boot_epoch: u64,
        token: String,
        line: String,
    },
    PortClose {
        boot_epoch: u64,
        token: String,
    },
    Terminate,
}

enum ProbePhase {
    AwaitingVmLoad {
        deadline: Instant,
    },
    AwaitingPingAck {
        deadline: Instant,
        ping_nonce: u32,
    },
    SwitchingProbeWorkspace {
        deadline: Instant,
        nonce: u32,
        probe_nonce: String,
    },
    RunningProbeCommand {
        deadline: Instant,
        probe_nonce: String,
        output_buf: Vec<u8>,
        spawn_acked: bool,
    },
    VerifyingOpfsRoundTrip {
        deadline: Instant,
        nonce: u32,
        probe_nonce: String,
        witness: WasmGuestWitness,
    },
    VerifyingTrim {
        deadline: Instant,
        nonce: u32,
        witness: WasmGuestWitness,
    },
    Settled,
}

struct LiveHandleEntry {
    fence: HandleFence,
    wire_handle_id: u32,
    serial: u64,
    tty: bool,
    next_input_seq: u32,
    launched_by: Request,
    workspace_key: String,
    output_id: String,
    revoked: bool,
    model_cursor: u64,
    interaction: Weak<()>,
    port_token: Option<String>,
    log: Arc<Mutex<HandleLog>>,
}

impl LiveHandleEntry {
    fn retireable(&self) -> bool {
        let finished = self
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished();
        self.interaction.strong_count() == 0 && finished
    }

    fn wait(&mut self, id: String, until: Instant, poll: bool, submitted_input: bool) -> WasmWait {
        let lease = Arc::new(());
        self.interaction = Arc::downgrade(&lease);
        WasmWait {
            id,
            owner: Owner {
                generation: self.fence.generation,
                core: self.fence.core,
                actor: self.fence.actor,
            },
            boot_epoch: self.fence.boot_epoch,
            until,
            poll,
            submitted_input,
            _lease: lease,
        }
    }
}

struct ArchivedEntry {
    owner: Owner,
    serial: u64,
    log: Arc<Mutex<HandleLog>>,
}

type ReplyWaiter<T> = Arc<Mutex<(Option<Result<T>>, Option<std::task::Waker>)>>;

struct SharedVmState {
    options: WasmTerminalOptions,
    target_memory_mib: usize,
    oom_retried: bool,
    ssd_reseed_attempted: bool,
    boot_progress: WasmBootProgress,
    boot_epoch: u64,
    ready_flag: Arc<AtomicBool>,
    state: WasmGuestState,
    probe: ProbePhase,
    state_dirty: bool,
    ssd_backed: bool,
    guest_control_ready: bool,
    storage_stats: StorageStats,
    next_control_nonce: u32,
    next_wire_handle: u32,
    next_serial: u64,
    active_workspace: Option<String>,
    last_activity_at: Instant,
    last_trim_at: Instant,
    trim_in_progress: bool,
    pending_auto_trim_nonce: Option<u32>,
    idle_trim_timer_armed: bool,
    spool: HostMemorySpool,
    handles: BTreeMap<String, LiveHandleEntry>,
    wire_to_session: BTreeMap<(u64, u32), String>,
    archives: BTreeMap<String, ArchivedEntry>,
    tool_ports: BTreeMap<(u64, String), mpsc::Sender<String>>,
    home_list_waiters: BTreeMap<u32, ReplyWaiter<Vec<String>>>,
    home_mkdir_waiters: BTreeMap<u32, ReplyWaiter<()>>,
    pending_home_rpcs: VecDeque<PendingHomeRpc>,
    deferred_wakers: Vec<std::task::Waker>,
    outbound: VecDeque<OutboundWorkerMsg>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SharedVmState {
    fn alloc_control_nonce(&mut self) -> u32 {
        let nonce = self.next_control_nonce;
        self.next_control_nonce = nonce.wrapping_add(1).max(1);
        nonce
    }
}

enum JsVmHostTransport {
    Iframe {
        iframe: web_sys::HtmlIFrameElement,
        port1: web_sys::MessagePort,
        _on_load: Closure<dyn FnMut(web_sys::Event)>,
        _on_error: Closure<dyn FnMut(web_sys::Event)>,
    },
    Worker {
        worker: web_sys::Worker,
        _on_error: Closure<dyn FnMut(web_sys::Event)>,
    },
}

struct JsVmHost {
    transport: JsVmHostTransport,
    _on_message: Closure<dyn FnMut(web_sys::MessageEvent)>,
}

thread_local! {
    static JS_HOSTS: RefCell<BTreeMap<u64, JsVmHost>> = const { RefCell::new(BTreeMap::new()) };
}

static NEXT_RUNTIME_ID: AtomicU64 = AtomicU64::new(1);

fn random_hex_128() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Terminal randomness is unavailable"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn random_u32_nonzero() -> u32 {
    let mut bytes = [0_u8; 4];
    let _ = getrandom::fill(&mut bytes);
    let val = u32::from_le_bytes(bytes);
    if val == 0 { 0xD14C_0001 } else { val }
}

/// Wait token returned by `exec` / `interact` and polled via `poll`.
pub struct WasmWait {
    pub(crate) id: String,
    owner: Owner,
    boot_epoch: u64,
    until: Instant,
    poll: bool,
    submitted_input: bool,
    _lease: Arc<()>,
}

/// Launch-scoped `/dl-port/<token>` RPC handle connecting guest `dl-bash` tool
/// invocations (`tools`, `github`, `mcp`, `webfetch`, `websearch`, `mcp__*`)
/// back to `bash_tools::Port` on the main WASM thread with zero polling.
pub struct WasmToolPort {
    runtime_id: u64,
    shared: Arc<Mutex<SharedVmState>>,
    boot_epoch: u64,
    token: String,
    guest_path: String,
    rx: mpsc::Receiver<String>,
    closed: bool,
}

impl WasmToolPort {
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Guest path passed to `--dl-tool-port` / `DL_TOOL_PORT` (`/dl-port/<token>`).
    pub fn guest_dir(&self) -> &str {
        &self.guest_path
    }

    /// Guest scoped binary directory (`/dl-port/<token>/bin`) containing launch
    /// tool command symlinks (`tools`, `webfetch`, `websearch`, `mcp`, `github`, `mcp__*`).
    pub fn guest_bin_dir(&self) -> String {
        format!("{}/bin", self.guest_path)
    }

    /// Drain the next parsed `daat_locus_bash::tool_port::Frame` written by the guest.
    pub fn next_frame(&mut self) -> Result<Option<ToolPortFrame>> {
        match self.rx.try_recv() {
            Ok(line) => {
                let frame: ToolPortFrame = serde_json::from_str(&line)
                    .context("Malformed tool_port request JSON from Linux guest")?;
                Ok(Some(frame))
            }
            Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => Ok(None),
        }
    }

    /// Push a `daat_locus_bash::tool_port::Reply` immediately into `/dl-port/<token>/responses`.
    pub fn send_reply(&self, reply: &ToolPortReply) -> Result<()> {
        let mut line = serde_json::to_string(reply)?;
        line.push('\n');
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if guard.boot_epoch != self.boot_epoch {
                bail!("VM rebooted before tool_port reply could be delivered");
            }
            guard.outbound.push_back(OutboundWorkerMsg::PortResponse {
                boot_epoch: self.boot_epoch,
                token: self.token.clone(),
                line,
            });
        }
        flush_outbound(self.runtime_id, &self.shared);
        Ok(())
    }

    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .tool_ports
                .remove(&(self.boot_epoch, self.token.clone()));
            if guard.boot_epoch == self.boot_epoch {
                guard.outbound.push_back(OutboundWorkerMsg::PortClose {
                    boot_epoch: self.boot_epoch,
                    token: self.token.clone(),
                });
            }
        }
        flush_outbound(self.runtime_id, &self.shared);
    }
}

impl Drop for WasmToolPort {
    fn drop(&mut self) {
        self.close();
    }
}

/// Thread-safe handle to the in-browser `v86` WASM Linux terminal multiplexer.
#[derive(Clone)]
pub struct Guest {
    runtime_id: u64,
    ready_flag: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedVmState>>,
}

impl Guest {
    /// Start the hidden same-origin QEMU coordinator and initiate the asynchronous
    /// `WasmGuestAssumptions` startup verification probe when Cross-Origin Isolation
    /// (`SharedArrayBuffer`) is active.
    pub fn start(options: WasmTerminalOptions) -> Result<Self> {
        let runtime_id = NEXT_RUNTIME_ID.fetch_add(1, Ordering::Relaxed);
        let boot_epoch = 1_u64;
        let deadline = Instant::now() + VM_BOOT_TIMEOUT;
        let ready_flag = Arc::new(AtomicBool::new(false));
        let isolated = browser_cross_origin_isolated();

        let initial_progress = WasmBootProgress {
            stage: WasmBootStage::PreparingStorage,
            percent: wasm_boot_percent(WasmBootStage::PreparingStorage, 0, 100),
            loaded_bytes: 0,
            total_bytes: 0,
            memory_mib: WASM_GUEST_MEMORY_MIB as u32,
            oom_retry: false,
            first_boot_unpack: false,
        };
        let (initial_state, initial_probe, dirty) = if isolated {
            (
                WasmGuestState::Booting(initial_progress),
                ProbePhase::AwaitingVmLoad { deadline },
                false,
            )
        } else {
            (
                WasmGuestState::Unavailable(
                    "64-bit x86_64 Linux VM requires Cross-Origin Isolation (SharedArrayBuffer)"
                        .into(),
                ),
                ProbePhase::Settled,
                true,
            )
        };

        let now = Instant::now();
        let mut shared_state = SharedVmState {
            options: options.clone(),
            target_memory_mib: WASM_GUEST_MEMORY_MIB,
            oom_retried: false,
            ssd_reseed_attempted: false,
            boot_progress: initial_progress,
            boot_epoch,
            ready_flag: Arc::clone(&ready_flag),
            state: initial_state,
            probe: initial_probe,
            state_dirty: dirty,
            ssd_backed: false,
            guest_control_ready: false,
            storage_stats: StorageStats::default(),
            next_control_nonce: 1,
            next_wire_handle: FIRST_USER_WIRE_HANDLE,
            next_serial: 0,
            active_workspace: None,
            last_activity_at: now,
            last_trim_at: now,
            trim_in_progress: false,
            pending_auto_trim_nonce: None,
            idle_trim_timer_armed: false,
            spool: HostMemorySpool::default(),
            handles: BTreeMap::new(),
            wire_to_session: BTreeMap::new(),
            archives: BTreeMap::new(),
            tool_ports: BTreeMap::new(),
            home_list_waiters: BTreeMap::new(),
            home_mkdir_waiters: BTreeMap::new(),
            pending_home_rpcs: VecDeque::new(),
            deferred_wakers: Vec::new(),
            outbound: VecDeque::new(),
            wake: None,
        };
        if isolated {
            shared_state.outbound.push_back(OutboundWorkerMsg::Boot {
                boot_epoch,
                options: options.clone(),
                memory_mib: WASM_GUEST_MEMORY_MIB,
                force_reseed: false,
            });
        }

        let shared = Arc::new(Mutex::new(shared_state));
        spawn_js_vm_host(
            runtime_id,
            &options.vm_host_html_url,
            &options.worker_script_url,
            Arc::clone(&shared),
        )?;
        flush_outbound(runtime_id, &shared);

        Ok(Self {
            runtime_id,
            ready_flag,
            shared,
        })
    }

    /// List subdirectories under `/root/<rel_path>` inside the Linux VM via `dl-guestd`.
    pub fn list_home_dirs(&self, rel_path: &str) -> WasmReplyFuture<Vec<String>> {
        let Ok(clean) = normalize_home_subpath(rel_path, false) else {
            return WasmReplyFuture::failed(anyhow::anyhow!("Invalid guest directory"));
        };
        if !JS_HOSTS.with(|map| map.borrow().contains_key(&self.runtime_id)) {
            return WasmReplyFuture::failed(anyhow::anyhow!("WASM Linux VM host is unavailable"));
        }
        let (future, waiter) = WasmReplyFuture::pending();
        let should_flush = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let WasmGuestState::Unavailable(ref reason) = guard.state {
                return WasmReplyFuture::failed(anyhow::anyhow!("{reason}"));
            }
            let nonce = guard.alloc_control_nonce();
            guard.home_list_waiters.insert(nonce, waiter);
            if guard.guest_control_ready {
                let epoch = guard.boot_epoch;
                match encode_list_dirs_frame(nonce, &clean) {
                    Ok(frame) => {
                        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                            boot_epoch: epoch,
                            frame,
                        });
                        true
                    }
                    Err(err) => {
                        if let Some(w) = guard.home_list_waiters.remove(&nonce) {
                            stash_failed_waiter(w, err, &mut guard.deferred_wakers);
                        }
                        false
                    }
                }
            } else {
                guard.pending_home_rpcs.push_back(PendingHomeRpc::List {
                    nonce,
                    rel_path: clean,
                });
                false
            }
        };
        if should_flush {
            flush_outbound(self.runtime_id, &self.shared);
        }
        let wakers = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut guard.deferred_wakers)
        };
        for waker in wakers {
            waker.wake();
        }
        future
    }

    /// Create a directory at `/root/<rel_path>` inside the Linux VM via `dl-guestd`.
    pub fn create_home_dir(&self, rel_path: &str) -> WasmReplyFuture<()> {
        let Ok(clean) = normalize_home_subpath(rel_path, true) else {
            return WasmReplyFuture::failed(anyhow::anyhow!("Invalid directory name"));
        };
        if !JS_HOSTS.with(|map| map.borrow().contains_key(&self.runtime_id)) {
            return WasmReplyFuture::failed(anyhow::anyhow!("WASM Linux VM host is unavailable"));
        }
        let (future, waiter) = WasmReplyFuture::pending();
        let should_flush = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let WasmGuestState::Unavailable(ref reason) = guard.state {
                return WasmReplyFuture::failed(anyhow::anyhow!("{reason}"));
            }
            let nonce = guard.alloc_control_nonce();
            guard.home_mkdir_waiters.insert(nonce, waiter);
            if guard.guest_control_ready {
                let epoch = guard.boot_epoch;
                match encode_mkdir_frame(nonce, &clean) {
                    Ok(frame) => {
                        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                            boot_epoch: epoch,
                            frame,
                        });
                        true
                    }
                    Err(err) => {
                        if let Some(w) = guard.home_mkdir_waiters.remove(&nonce) {
                            stash_failed_waiter(w, err, &mut guard.deferred_wakers);
                        }
                        false
                    }
                }
            } else {
                guard.pending_home_rpcs.push_back(PendingHomeRpc::Mkdir {
                    nonce,
                    rel_path: clean,
                });
                false
            }
        };
        if should_flush {
            flush_outbound(self.runtime_id, &self.shared);
        }
        let wakers = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut guard.deferred_wakers)
        };
        for waker in wakers {
            waker.wake();
        }
        future
    }

    /// Register a host wake callback fired whenever guest output, exit status,
    /// tool-port requests, or startup probe transitions arrive from the coordinator.
    #[allow(dead_code)]
    pub fn set_wake_callback(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.wake = Some(callback);
    }

    /// `DL.Terminal.wasmGuestLaunch`: returns `true` iff Cross-Origin Isolation is active
    /// and the VM booted and passed all six `WasmGuestAssumptions` startup probe checks.
    pub fn ready(&self) -> bool {
        wasm_guest_launch(
            browser_cross_origin_isolated(),
            self.ready_flag.load(Ordering::Acquire),
        )
    }

    pub fn probe_pending(&self) -> bool {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.state_dirty
            || matches!(
                guard.state,
                WasmGuestState::Booting(_) | WasmGuestState::Probing(_)
            )
    }

    pub fn status(&self) -> WasmGuestState {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone()
    }

    /// Poll startup probe timeout, check automatic idle TRIM, and drain dirty transition bit (`Host::poll_probe`).
    pub fn poll_probe(&self) -> bool {
        let mut should_flush = false;
        let mut wakers = Vec::new();
        let changed = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let timed_out = match &guard.probe {
                ProbePhase::AwaitingVmLoad { deadline }
                | ProbePhase::AwaitingPingAck { deadline, .. }
                | ProbePhase::SwitchingProbeWorkspace { deadline, .. }
                | ProbePhase::RunningProbeCommand { deadline, .. }
                | ProbePhase::VerifyingOpfsRoundTrip { deadline, .. }
                | ProbePhase::VerifyingTrim { deadline, .. } => Instant::now() >= *deadline,
                ProbePhase::Settled => false,
            };
            if timed_out {
                fail_guest_locked(
                    &mut guard,
                    "WASM Linux VM startup probe timed out before reaching a verified shell",
                );
                wakers = std::mem::take(&mut guard.deferred_wakers);
                should_flush = true;
            } else if maybe_trigger_or_schedule_auto_trim_locked(&mut guard) {
                should_flush = true;
            }
            std::mem::replace(&mut guard.state_dirty, false)
        };
        if should_flush {
            flush_outbound(self.runtime_id, &self.shared);
        }
        for waker in wakers {
            waker.wake();
        }
        changed
    }

    /// Open a launch-scoped `/dl-port/<token>` directory in `v86`'s `9p` tree.
    pub fn open_tool_port(&self, commands: &[String]) -> Result<WasmToolPort> {
        for cmd in commands {
            ensure!(
                daat_locus_bash::tool_port::command_name(cmd),
                "Invalid scoped tool command name: {cmd}"
            );
        }
        let token = random_hex_128()?;
        let guest_path = format!("/dl-port/{token}");
        let (tx, rx) = mpsc::channel();
        let boot_epoch = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(
                matches!(&guard.state, WasmGuestState::Ready(w) if w.verified()),
                "WASM Linux terminal runtime is not ready"
            );
            let epoch = guard.boot_epoch;
            guard.tool_ports.insert((epoch, token.clone()), tx);
            guard.outbound.push_back(OutboundWorkerMsg::PortOpen {
                boot_epoch: epoch,
                token: token.clone(),
                commands: commands.to_vec(),
            });
            epoch
        };
        flush_outbound(self.runtime_id, &self.shared);
        Ok(WasmToolPort {
            runtime_id: self.runtime_id,
            shared: Arc::clone(&self.shared),
            boot_epoch,
            token,
            guest_path,
            rx,
            closed: false,
        })
    }

    /// Resolve a user/model `workdir` against `/workspace` (or the bound `/root/...` path)
    /// (`DL.Terminal.selectWorkdir`).
    pub fn resolve_workdir(workspace_spec: &str, workdir: Option<&str>) -> Result<String> {
        let Some(raw) = workdir.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(WASM_WORKSPACE_MOUNT.to_owned());
        };
        ensure!(
            !raw.contains('\0') && !raw.contains('\\'),
            "Terminal working directory contains invalid characters"
        );
        // Reject Windows drive-relative or ambiguous paths (`DL.Terminal.Workdir.ambiguous`).
        if raw.as_bytes().get(1) == Some(&b':') {
            bail!("Ambiguous drive-qualified working directory is not valid in WASM Linux");
        }

        let is_guest_home_ws = workspace_spec == GUEST_HOME || workspace_spec.starts_with("/root/");
        let relative_part = if raw == WASM_WORKSPACE_MOUNT {
            ""
        } else if let Some(rest) = raw.strip_prefix("/workspace/") {
            rest
        } else if is_guest_home_ws && raw == workspace_spec {
            ""
        } else if workspace_spec == GUEST_HOME
            && let Some(rest) = raw.strip_prefix("/root/")
        {
            rest
        } else if is_guest_home_ws
            && let Some(rest) = raw
                .strip_prefix(workspace_spec)
                .and_then(|s| s.strip_prefix('/'))
        {
            rest
        } else if raw.starts_with('/') {
            bail!("Use /workspace or a relative working directory");
        } else {
            raw
        };

        let mut stack: Vec<&str> = Vec::new();
        for seg in relative_part.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    if stack.pop().is_none() {
                        bail!("Working directory escapes /workspace");
                    }
                }
                normal => stack.push(normal),
            }
        }
        if stack.is_empty() {
            Ok(WASM_WORKSPACE_MOUNT.to_owned())
        } else {
            Ok(format!("{WASM_WORKSPACE_MOUNT}/{}", stack.join("/")))
        }
    }

    /// Launch a `dl-bash` command inside the `v86` Linux VM, enforcing the 16-handle
    /// ceiling, Session OPFS `/workspace` binding, optional `/dl-port/<token>` bridge,
    /// and `(generation, core, actor, boot_epoch)` handle fence.
    pub fn exec(
        &self,
        owner: Owner,
        request: &Request,
        workspace_dir: &str,
        command: String,
        workdir: Option<&str>,
        tty: bool,
        yield_time_ms: Option<u64>,
        tool_port: Option<&WasmToolPort>,
    ) -> Result<WasmWait> {
        ensure!(
            !command.is_empty() && command.len() <= MAX_COMMAND_BYTES && !command.contains('\0'),
            "Terminal command is empty, too long or contains NUL"
        );
        let workspace_spec = validate_workspace_spec(workspace_dir)?;
        let guest_cwd = Self::resolve_workdir(&workspace_spec, workdir)?;
        let until = deadline_from_ms(yield_time_ms);

        let mut argv = vec!["/dl-bin/bash".to_owned()];
        argv.extend(CommandPath::command_args(command, true));
        let mut path_env = DEFAULT_GUEST_PATH.to_owned();
        let mut port_token = None;
        let mut env = vec![
            ("HOME".to_owned(), GUEST_HOME.to_owned()),
            ("TMPDIR".to_owned(), "/tmp".to_owned()),
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("DL_FAST_INPROCESS_BUILTINS".to_owned(), "1".to_owned()),
        ];

        if let Some(port) = tool_port {
            argv.push("--dl-tool-port".into());
            argv.push(port.guest_dir().to_owned());
            path_env = format!("{}:{DEFAULT_GUEST_PATH}", port.guest_bin_dir());
            env.push((
                daat_locus_bash::tool_port::ENV.to_owned(),
                port.guest_dir().to_owned(),
            ));
            port_token = Some(port.token().to_owned());
        }
        env.insert(0, ("PATH".to_owned(), path_env));

        let mut output_uuid_bytes = [0_u8; 16];
        getrandom::fill(&mut output_uuid_bytes)
            .map_err(|_| anyhow::anyhow!("Terminal archive randomness unavailable"))?;
        let output_id = Builder::from_random_bytes(output_uuid_bytes)
            .into_uuid()
            .to_string();

        let wait = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(
                matches!(&guard.state, WasmGuestState::Ready(w) if w.verified()),
                "WASM Linux terminal runtime is unavailable"
            );
            ensure!(
                !guard.archives.contains_key(&output_id),
                "Terminal archive ID collision"
            );
            if let Some(port) = tool_port {
                ensure!(
                    port.boot_epoch == guard.boot_epoch,
                    "Tool port belongs to a superseded VM boot epoch"
                );
            }

            if guard.handles.len() >= MAX_HANDLES {
                let stale = guard
                    .handles
                    .iter()
                    .filter(|(_, e)| e.retireable())
                    .min_by_key(|(_, e)| e.serial)
                    .map(|(id, _)| id.clone())
                    .context("Terminal process capacity is exhausted")?;
                if let Some(removed) = guard.handles.remove(&stale) {
                    guard
                        .wire_to_session
                        .remove(&(removed.fence.boot_epoch, removed.wire_handle_id));
                }
            }

            let boot_epoch = guard.boot_epoch;
            if guard.active_workspace.as_deref() != Some(workspace_spec.as_str()) {
                // Switching `/workspace` symlink in the shared guest fences any
                // still-live handles that were bound to the prior workspace directory.
                fence_locked(&mut guard, |_, _, ws| ws == workspace_spec);
                let switch_nonce = guard.alloc_control_nonce();
                let switch_frame = encode_switch_workspace_frame(switch_nonce, &workspace_spec)?;
                guard.active_workspace = Some(workspace_spec.clone());
                guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                    boot_epoch,
                    frame: encode_sync_fs_frame(switch_nonce),
                });
                guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                    boot_epoch,
                    frame: switch_frame,
                });
            }

            let wire_handle_id = guard.next_wire_handle;
            guard.next_wire_handle = guard
                .next_wire_handle
                .checked_add(1)
                .context("VM wire handle IDs exhausted")?;

            guard.next_serial = guard
                .next_serial
                .checked_add(1)
                .context("Terminal session IDs exhausted")?;
            let serial = guard.next_serial;
            let session_id = format!("{}:{serial}", owner.generation);

            let spawn_frame =
                encode_spawn_frame(wire_handle_id, tty, 80, 24, &guest_cwd, &argv, &env)?;
            guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                boot_epoch,
                frame: spawn_frame,
            });
            guard.last_activity_at = Instant::now();

            let log = Arc::new(Mutex::new(HandleLog::new(guard.spool.clone())));
            guard.archives.insert(
                output_id.clone(),
                ArchivedEntry {
                    owner,
                    serial,
                    log: Arc::clone(&log),
                },
            );

            let mut entry = LiveHandleEntry {
                fence: HandleFence {
                    generation: owner.generation,
                    core: owner.core,
                    actor: owner.actor,
                    boot_epoch,
                },
                wire_handle_id,
                serial,
                tty,
                next_input_seq: 1,
                launched_by: request.clone(),
                workspace_key: workspace_spec,
                output_id,
                revoked: false,
                model_cursor: 0,
                interaction: Weak::new(),
                port_token,
                log,
            };
            let wait = entry.wait(session_id.clone(), until, false, false);
            guard
                .wire_to_session
                .insert((boot_epoch, wire_handle_id), session_id.clone());
            guard.handles.insert(session_id, entry);
            wait
        };

        flush_outbound(self.runtime_id, &self.shared);
        Ok(wait)
    }

    /// Submit `chars` (or empty-string poll) to an owned PTY session (`DL.Terminal.effect`).
    pub fn interact(
        &self,
        owner: Owner,
        session_id: String,
        chars: String,
        yield_time_ms: Option<u64>,
    ) -> Result<WasmWait> {
        let until = deadline_from_ms(yield_time_ms);
        let submitted_input = !chars.is_empty();
        if submitted_input {
            ensure!(
                chars.len() <= MAX_INPUT_BYTES,
                "Terminal input exceeds 8192 bytes"
            );
        }

        let wait = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let current_epoch = guard.boot_epoch;
            let entry = guard
                .handles
                .get_mut(&session_id)
                .filter(|e| !e.revoked && e.fence.matches_owner(owner, current_epoch))
                .context("Unknown terminal session")?;
            ensure!(
                entry.interaction.strong_count() == 0,
                "Terminal session already has a pending call"
            );

            let mut outbound_frame = None;
            if submitted_input {
                ensure!(
                    entry.tty,
                    "Terminal stdin is closed; start with tty=true to provide input"
                );
                let mut log = entry.log.lock().unwrap_or_else(|e| e.into_inner());
                ensure!(log.live(), "Terminal process is no longer accepting input");
                ensure!(
                    !matches!(log.input, Some(InputStatus::Pending)),
                    "A terminal write is pending; poll with empty chars"
                );
                let seq = entry.next_input_seq;
                entry.next_input_seq = entry.next_input_seq.wrapping_add(1).max(1);
                log.input = Some(InputStatus::Pending);
                log.pending_input_seq = Some(seq);
                outbound_frame = Some((
                    current_epoch,
                    encode_write_stdin_frame(entry.wire_handle_id, seq, chars.as_bytes()),
                ));
            }
            let wait = entry.wait(session_id, until, true, submitted_input);
            if let Some((boot_epoch, frame)) = outbound_frame {
                guard
                    .outbound
                    .push_back(OutboundWorkerMsg::GuestFrame { boot_epoch, frame });
            }
            wait
        };

        if submitted_input {
            flush_outbound(self.runtime_id, &self.shared);
        }
        Ok(wait)
    }

    /// Non-blocking `DL.Terminal.replyReady` observation check called from `Backend::pump()`.
    pub fn poll(&self, wait: &WasmWait) -> Result<Option<Outcome>> {
        let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let current_epoch = guard.boot_epoch;
        let entry = guard
            .handles
            .get_mut(&wait.id)
            .filter(|e| {
                !e.revoked
                    && e.fence.boot_epoch == wait.boot_epoch
                    && e.fence.matches_owner(wait.owner, current_epoch)
            })
            .context("Unknown terminal session")?;

        let log = entry.log.lock().unwrap_or_else(|e| e.into_inner());
        let ready = log.finished()
            || Instant::now() >= wait.until
            || (log.status == TerminalStatus::Running
                && wait.poll
                && log.stream.len > entry.model_cursor
                && !matches!(log.input, Some(InputStatus::Pending)));
        if !ready {
            return Ok(None);
        }

        let page = match log.page(&entry.output_id, entry.model_cursor) {
            Ok(page) => page,
            Err(err) => {
                let repair = json!({
                    "output_id": entry.output_id,
                    "output_cursor": entry.model_cursor,
                    "output_incomplete": true,
                    "error": err.to_string(),
                    "state": log.status,
                });
                return Ok(Some(Outcome::Failure(repair.to_string().into())));
            }
        };
        let result = log.model_result(&wait.id, page.clone(), wait.submitted_input);
        drop(log);
        entry.model_cursor = page.next_output_cursor;
        Ok(Some(result))
    }

    /// Fence handles failing `keep`, sending `TAG_KILL` (`kill(-pgid, SIGKILL)`)
    /// to the guest process group and closing any attached `/dl-port/<token>`.
    /// Evaluates `keep` strictly outside `self.shared` so caller predicates (such
    /// as `Store::terminal_available` or `Host::workspace`) can never recursively
    /// acquire `SharedVmState` on single-threaded `wasm32-unknown-unknown`.
    pub fn fence(&self, keep: impl Fn(Owner, &Request, &str) -> bool) {
        let candidates: Vec<(String, HandleFence, Request, String)> = {
            let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .handles
                .iter()
                .filter(|(_, entry)| !entry.revoked)
                .map(|(id, entry)| {
                    (
                        id.clone(),
                        entry.fence,
                        entry.launched_by.clone(),
                        entry.workspace_key.clone(),
                    )
                })
                .collect()
        };
        let mut revoked_targets = Vec::new();
        for (id, fence, launched_by, workspace_key) in candidates {
            let owner = Owner {
                generation: fence.generation,
                core: fence.core,
                actor: fence.actor,
            };
            if !keep(owner, &launched_by, &workspace_key) {
                revoked_targets.push((id, fence));
            }
        }
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            revoke_and_prune_locked(&mut guard, &revoked_targets);
        }
        flush_outbound(self.runtime_id, &self.shared);
    }

    pub fn stop_all(&self) {
        self.fence(|_, _, _| false);
    }

    pub fn stop_session(&self, core: Actor) {
        self.fence(|owner, _, _| owner.core != core);
    }

    pub fn needs_fence(&self) -> bool {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.handles.values().any(|entry| {
            entry.revoked
                || !entry
                    .log
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .finished()
        })
    }

    pub fn port_state(&self, session_id: &str) -> Option<bool> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .handles
            .get(session_id)
            .filter(|e| !e.revoked && e.fence.boot_epoch == guard.boot_epoch)
            .map(|e| e.log.lock().unwrap_or_else(|err| err.into_inner()).live())
    }

    pub fn revision_tuples(&self) -> Vec<(u64, TerminalStatus, u64)> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .handles
            .values()
            .filter(|e| !e.revoked)
            .map(|e| {
                let log = e.log.lock().unwrap_or_else(|err| err.into_inner());
                (e.serial, log.status, log.stream.len)
            })
            .collect()
    }

    pub fn output(&self, core: Actor) -> Vec<TerminalOutput> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut snapshots: Vec<_> = guard
            .handles
            .values()
            .filter(|e| !e.revoked && e.fence.core == core)
            .map(|e| {
                let log = e.log.lock().unwrap_or_else(|err| err.into_inner());
                let page = log.page("", 0);
                let output_incomplete = log.is_incomplete() || page.is_err();
                let (output, omitted_bytes) = page.map_or_else(
                    |_| (String::new(), log.stream.len),
                    |p| (p.output, log.stream.len - p.next_output_cursor),
                );
                let (exit_code, signal) = log.exit_fields();
                TerminalOutput {
                    generation: e.fence.generation,
                    serial: e.serial,
                    status: log.status,
                    exit_code,
                    signal,
                    output,
                    omitted_bytes,
                    output_incomplete,
                    error: log.error.clone().or_else(|| log.stream.error.clone()),
                }
            })
            .collect();
        snapshots.sort_unstable_by_key(|e| e.serial);
        snapshots
    }

    pub fn read_worker(
        &self,
        owner: Owner,
        output_id: &str,
        cursor: u64,
    ) -> Result<TerminalOutputPage> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let archive = guard
            .archives
            .get(output_id)
            .filter(|a| a.owner == owner)
            .context("Unknown terminal output")?;
        let page = archive
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .page(output_id, cursor);
        page
    }

    pub fn read_owner(
        &self,
        core: Actor,
        output_id: &str,
        cursor: u64,
    ) -> Result<TerminalOutputPage> {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let archive = guard
            .archives
            .get(output_id)
            .filter(|a| a.owner.core == core)
            .context("Unknown terminal output")?;
        let page = archive
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .page(output_id, cursor);
        page
    }

    pub fn export(&self, core: Actor, mut writer: impl Write) -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut streams: Vec<_> = guard
            .archives
            .iter()
            .filter(|(_, a)| a.owner.core == core)
            .collect();
        streams.sort_unstable_by_key(|(_, a)| a.serial);
        writer.write_all(b"[")?;
        for (i, (id, archive)) in streams.into_iter().enumerate() {
            if i != 0 {
                writer.write_all(b",")?;
            }
            writer.write_all(b"{\"metadata\":")?;
            let log = archive.log.lock().unwrap_or_else(|e| e.into_inner());
            let (code, signal) = log.exit_fields();
            let total = log.stream.len;
            serde_json::to_writer(
                &mut writer,
                &json!({
                    "output_id": id,
                    "serial": archive.serial,
                    "generation": archive.owner.generation,
                    "worker": archive.owner.actor,
                    "status": log.status,
                    "exit_code": code,
                    "signal": signal,
                    "output_bytes": total,
                    "output_incomplete": log.is_incomplete(),
                    "missing_output_bytes": log.stream.missing,
                    "output_error": log.stream.error,
                    "error": log.error,
                }),
            )?;
            writer.write_all(b",\"output_base64\":[")?;
            let mut start = 0_u64;
            while start < total {
                let end = total.min(start.saturating_add(PAGE_BYTES as u64));
                let bytes = log.stream.read(start, end);
                if start != 0 {
                    writer.write_all(b",")?;
                }
                serde_json::to_writer(&mut writer, &STANDARD.encode(bytes))?;
                start = end;
            }
            drop(log);
            writer.write_all(b"],\"export\":")?;
            serde_json::to_writer(
                &mut writer,
                &json!({"exported_bytes": start, "read_error": Value::Null}),
            )?;
            writer.write_all(b"}")?;
        }
        writer.write_all(b"]")?;
        Ok(())
    }
}

use serde_json::Value;

fn deadline_from_ms(ms: Option<u64>) -> Instant {
    Instant::now() + Duration::from_millis(ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS))
}

fn active_live_handle_count_locked(guard: &SharedVmState) -> usize {
    guard
        .handles
        .values()
        .filter(|entry| {
            !entry.revoked
                && !entry
                    .log
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .finished()
        })
        .count()
}

fn note_guest_activity_idle_check_locked(guard: &mut SharedVmState) {
    guard.last_activity_at = Instant::now();
    let booted = matches!(&guard.state, WasmGuestState::Ready(w) if w.verified());
    if booted && !guard.trim_in_progress && active_live_handle_count_locked(guard) == 0 {
        let epoch = guard.boot_epoch;
        guard
            .outbound
            .push_back(OutboundWorkerMsg::GetStorageStats { boot_epoch: epoch });
    }
}

fn maybe_trigger_or_schedule_auto_trim_locked(guard: &mut SharedVmState) -> bool {
    let booted = matches!(&guard.state, WasmGuestState::Ready(w) if w.verified());
    if !booted || guard.trim_in_progress {
        return false;
    }
    let active_handles = active_live_handle_count_locked(guard);
    if active_handles != 0 {
        return false;
    }
    let now = Instant::now();
    let idle_secs = now
        .saturating_duration_since(guard.last_activity_at)
        .as_secs();
    let since_last_trim_secs = now.saturating_duration_since(guard.last_trim_at).as_secs();
    let written_mib = guard.storage_stats.written_since_trim_mib;
    if wasm_auto_trim_due(
        booted,
        active_handles,
        written_mib,
        idle_secs,
        since_last_trim_secs,
    ) {
        let nonce = guard.alloc_control_nonce();
        let epoch = guard.boot_epoch;
        guard.trim_in_progress = true;
        guard.pending_auto_trim_nonce = Some(nonce);
        guard.idle_trim_timer_armed = false;
        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
            boot_epoch: epoch,
            frame: encode_trim_fs_frame(nonce),
        });
        return true;
    }
    if written_mib >= WASM_TRIM_MIN_WRITTEN_MIB && !guard.idle_trim_timer_armed {
        let wait_idle = WASM_TRIM_IDLE_SECS.saturating_sub(idle_secs);
        let wait_cool = WASM_TRIM_COOLDOWN_SECS.saturating_sub(since_last_trim_secs);
        let wait_secs = wait_idle.max(wait_cool).max(1);
        let epoch = guard.boot_epoch;
        guard.idle_trim_timer_armed = true;
        guard
            .outbound
            .push_back(OutboundWorkerMsg::ScheduleIdleTrimTick {
                boot_epoch: epoch,
                delay_ms: wait_secs.saturating_mul(1000).saturating_add(250),
            });
        return true;
    }
    false
}

fn flush_pending_home_rpcs_locked(guard: &mut SharedVmState) {
    let epoch = guard.boot_epoch;
    let pending = std::mem::take(&mut guard.pending_home_rpcs);
    for req in pending {
        match req {
            PendingHomeRpc::List { nonce, rel_path } => {
                match encode_list_dirs_frame(nonce, &rel_path) {
                    Ok(frame) => {
                        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                            boot_epoch: epoch,
                            frame,
                        });
                    }
                    Err(err) => {
                        if let Some(waiter) = guard.home_list_waiters.remove(&nonce) {
                            stash_failed_waiter(waiter, err, &mut guard.deferred_wakers);
                        }
                    }
                }
            }
            PendingHomeRpc::Mkdir { nonce, rel_path } => match encode_mkdir_frame(nonce, &rel_path)
            {
                Ok(frame) => {
                    guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                        boot_epoch: epoch,
                        frame,
                    });
                }
                Err(err) => {
                    if let Some(waiter) = guard.home_mkdir_waiters.remove(&nonce) {
                        stash_failed_waiter(waiter, err, &mut guard.deferred_wakers);
                    }
                }
            },
        }
    }
}

fn revoke_and_prune_locked(guard: &mut SharedVmState, revoked_targets: &[(String, HandleFence)]) {
    let current_epoch = guard.boot_epoch;
    let mut kill_frames = Vec::new();
    let mut closed_ports = Vec::new();

    for (id, expected_fence) in revoked_targets {
        if let Some(entry) = guard.handles.get_mut(id)
            && !entry.revoked
            && entry.fence == *expected_fence
        {
            entry.revoked = true;
            if entry.fence.boot_epoch == current_epoch {
                kill_frames.push(encode_kill_frame(entry.wire_handle_id));
                if let Some(token) = entry.port_token.take() {
                    closed_ports.push(token);
                }
            }
        }
    }

    guard.handles.retain(|_, entry| {
        let retain = !entry.revoked || !entry.retireable();
        if !retain {
            guard
                .wire_to_session
                .remove(&(entry.fence.boot_epoch, entry.wire_handle_id));
        }
        retain
    });

    for token in closed_ports {
        guard.tool_ports.remove(&(current_epoch, token.clone()));
        guard.outbound.push_back(OutboundWorkerMsg::PortClose {
            boot_epoch: current_epoch,
            token,
        });
    }
    let revoked_any = !kill_frames.is_empty();
    for frame in kill_frames {
        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
            boot_epoch: current_epoch,
            frame,
        });
    }
    if revoked_any {
        note_guest_activity_idle_check_locked(guard);
    }
}

fn fence_locked(guard: &mut SharedVmState, keep: impl Fn(Owner, &Request, &str) -> bool) {
    let current_epoch = guard.boot_epoch;
    let mut kill_frames = Vec::new();
    let mut closed_ports = Vec::new();

    guard.handles.retain(|_, entry| {
        let owner = Owner {
            generation: entry.fence.generation,
            core: entry.fence.core,
            actor: entry.fence.actor,
        };
        if !entry.revoked && !keep(owner, &entry.launched_by, &entry.workspace_key) {
            entry.revoked = true;
            if entry.fence.boot_epoch == current_epoch {
                kill_frames.push(encode_kill_frame(entry.wire_handle_id));
                if let Some(token) = entry.port_token.take() {
                    closed_ports.push(token);
                }
            }
        }
        let retain = !entry.revoked || !entry.retireable();
        if !retain {
            guard
                .wire_to_session
                .remove(&(entry.fence.boot_epoch, entry.wire_handle_id));
        }
        retain
    });

    for token in closed_ports {
        guard.tool_ports.remove(&(current_epoch, token.clone()));
        guard.outbound.push_back(OutboundWorkerMsg::PortClose {
            boot_epoch: current_epoch,
            token,
        });
    }
    for frame in kill_frames {
        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
            boot_epoch: current_epoch,
            frame,
        });
    }
}

fn normalize_home_subpath(raw_rel: &str, require_non_empty: bool) -> Result<String> {
    let trimmed = raw_rel.trim();
    ensure!(
        !trimmed.contains('\\') && !trimmed.contains('\0') && !trimmed.contains(':'),
        "Invalid guest directory"
    );
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() {
            continue;
        }
        ensure!(seg != "." && seg != "..", "Invalid guest directory");
        parts.push(seg);
    }
    ensure!(
        !require_non_empty || !parts.is_empty(),
        "Invalid directory name"
    );
    Ok(parts.join("/"))
}

pub(crate) fn validate_workspace_spec(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && !trimmed.contains('\0')
            && !trimmed.contains('\\')
            && !trimmed.contains(':'),
        "Host filesystem project folders are unavailable in the browser terminal"
    );
    if trimmed == GUEST_HOME {
        return Ok(GUEST_HOME.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("/root/") {
        let mut segments = Vec::new();
        for seg in rest.split('/') {
            ensure!(
                !seg.is_empty() && seg != "." && seg != "..",
                "Host filesystem project folders are unavailable in the browser terminal"
            );
            segments.push(seg);
        }
        ensure!(
            !segments.is_empty(),
            "Host filesystem project folders are unavailable in the browser terminal"
        );
        return Ok(format!("/root/{}", segments.join("/")));
    }
    ensure!(
        !trimmed.starts_with('/')
            && !trimmed.contains('/')
            && trimmed != "."
            && trimmed != ".."
            && !trimmed.contains(".."),
        "Host filesystem project folders are unavailable in the browser terminal"
    );
    Ok(trimmed.to_owned())
}

fn stash_waiter_result<T>(
    waiter: ReplyWaiter<T>,
    result: Result<T>,
    deferred_wakers: &mut Vec<std::task::Waker>,
) {
    let mut slot = waiter.lock().unwrap_or_else(|e| e.into_inner());
    slot.0 = Some(result);
    if let Some(waker) = slot.1.take() {
        deferred_wakers.push(waker);
    }
}

fn stash_failed_waiter<T>(
    waiter: ReplyWaiter<T>,
    err: anyhow::Error,
    deferred_wakers: &mut Vec<std::task::Waker>,
) {
    stash_waiter_result(waiter, Err(err), deferred_wakers);
}

fn fail_guest_locked(guard: &mut SharedVmState, reason: impl Into<String>) {
    let reason = reason.into();
    web_sys::console::warn_1(&JsValue::from_str(&format!("[dl-wasm-linux] {reason}")));
    guard.ready_flag.store(false, Ordering::Release);
    guard.state = WasmGuestState::Unavailable(reason.clone());
    guard.probe = ProbePhase::Settled;
    guard.state_dirty = true;
    guard.guest_control_ready = false;
    guard.trim_in_progress = false;
    guard.pending_auto_trim_nonce = None;
    guard.idle_trim_timer_armed = false;
    guard.pending_home_rpcs.clear();
    // Increment `boot_epoch` so any trailing Worker frames are fenced out immediately.
    let old_epoch = guard.boot_epoch;
    guard.boot_epoch = guard.boot_epoch.saturating_add(1);
    guard.tool_ports.retain(|(epoch, _), _| *epoch != old_epoch);
    guard.wire_to_session.clear();
    for (_, waiter) in std::mem::take(&mut guard.home_list_waiters) {
        stash_failed_waiter(
            waiter,
            anyhow::anyhow!("WASM Linux VM Worker stopped"),
            &mut guard.deferred_wakers,
        );
    }
    for (_, waiter) in std::mem::take(&mut guard.home_mkdir_waiters) {
        stash_failed_waiter(
            waiter,
            anyhow::anyhow!("WASM Linux VM Worker stopped"),
            &mut guard.deferred_wakers,
        );
    }

    for entry in guard.handles.values() {
        let mut log = entry.log.lock().unwrap_or_else(|e| e.into_inner());
        if !log.finished() {
            log.status = TerminalStatus::Failed;
            log.incomplete = true;
            log.error = Some(format!("WASM Linux VM transport lost: {reason}"));
            if matches!(log.input, Some(InputStatus::Pending)) {
                log.input = Some(InputStatus::Failed(
                    "VM transport stopped before input delivery was confirmed".into(),
                ));
            }
        }
    }
    guard.outbound.push_back(OutboundWorkerMsg::Terminate);
}

// ============================================================================
// Incoming Worker Event Processing & `WasmGuestAssumptions` Startup Probe
// ============================================================================

fn update_boot_progress_locked(
    guard: &mut SharedVmState,
    probing: bool,
    mut next: WasmBootProgress,
) {
    if !guard.oom_retried
        && matches!(
            guard.state,
            WasmGuestState::Booting(_) | WasmGuestState::Probing(_)
        )
        && next.percent < guard.boot_progress.percent
        && next.stage == guard.boot_progress.stage
    {
        next.percent = guard.boot_progress.percent;
    }
    let next_state = if probing {
        WasmGuestState::Probing(next)
    } else {
        WasmGuestState::Booting(next)
    };
    if guard.state != next_state {
        guard.boot_progress = next;
        guard.state = next_state;
        guard.state_dirty = true;
    }
}

fn parse_boot_stage(name: &str) -> Option<WasmBootStage> {
    match name {
        "preparing_storage" => Some(WasmBootStage::PreparingStorage),
        "downloading_assets" => Some(WasmBootStage::DownloadingAssets),
        "decompressing_image" => Some(WasmBootStage::DecompressingImage),
        "starting_vm" => Some(WasmBootStage::StartingVm),
        "booting_kernel" => Some(WasmBootStage::BootingKernel),
        "verifying_runtime" => Some(WasmBootStage::VerifyingRuntime),
        _ => None,
    }
}

fn handle_worker_message(runtime_id: u64, shared: &Arc<Mutex<SharedVmState>>, data: &JsValue) {
    let msg_type = js_sys::Reflect::get(data, &JsValue::from_str("type"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    let msg_epoch = js_sys::Reflect::get(data, &JsValue::from_str("bootEpoch"))
        .ok()
        .and_then(|v| v.as_f64())
        .map(|n| n as u64)
        .unwrap_or(0);

    let wake_cb;
    {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        if msg_epoch != guard.boot_epoch {
            return;
        }
        wake_cb = guard.wake.clone();

        match msg_type.as_str() {
            "boot_progress" => {
                if matches!(
                    guard.state,
                    WasmGuestState::Booting(_) | WasmGuestState::Probing(_)
                ) {
                    let stage_str = js_sys::Reflect::get(data, &JsValue::from_str("stage"))
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_default();
                    if let Some(raw_stage) = parse_boot_stage(&stage_str) {
                        let get_u64 = |key: &str| -> u64 {
                            js_sys::Reflect::get(data, &JsValue::from_str(key))
                                .ok()
                                .and_then(|v| v.as_f64())
                                .filter(|n| *n >= 0.0 && n.is_finite())
                                .map(|n| n as u64)
                                .unwrap_or(0)
                        };
                        let holding_oom_retry = guard.oom_retried
                            && matches!(
                                raw_stage,
                                WasmBootStage::PreparingStorage
                                    | WasmBootStage::DownloadingAssets
                                    | WasmBootStage::DecompressingImage
                            );
                        let (stage, done, total, loaded_bytes, total_bytes, memory_mib) =
                            if holding_oom_retry {
                                (
                                    WasmBootStage::StartingVm,
                                    0,
                                    100,
                                    0,
                                    0,
                                    guard.target_memory_mib as u64,
                                )
                            } else {
                                (
                                    raw_stage,
                                    get_u64("done"),
                                    get_u64("total"),
                                    get_u64("loadedBytes"),
                                    get_u64("totalBytes"),
                                    get_u64("memoryMiB"),
                                )
                            };
                        let percent = wasm_boot_percent(stage, done, total);
                        let is_probing = matches!(guard.state, WasmGuestState::Probing(_));
                        let next = WasmBootProgress {
                            stage,
                            percent: percent.max(guard.boot_progress.percent),
                            loaded_bytes: if holding_oom_retry {
                                0
                            } else if loaded_bytes > 0 || stage == WasmBootStage::DownloadingAssets
                            {
                                loaded_bytes
                            } else {
                                guard.boot_progress.loaded_bytes
                            },
                            total_bytes: if holding_oom_retry {
                                0
                            } else if total_bytes > 0 || stage == WasmBootStage::DownloadingAssets {
                                total_bytes
                            } else {
                                guard.boot_progress.total_bytes
                            },
                            memory_mib: if memory_mib > 0 {
                                memory_mib as u32
                            } else {
                                guard.target_memory_mib as u32
                            },
                            oom_retry: guard.oom_retried,
                            first_boot_unpack: guard.boot_progress.first_boot_unpack
                                && stage == WasmBootStage::BootingKernel,
                        };
                        update_boot_progress_locked(&mut guard, is_probing, next);
                    }
                }
            }
            "vm_oom_retry" => {
                let detail = js_sys::Reflect::get(data, &JsValue::from_str("detail"))
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_else(|| "Out of memory allocating guest RAM".into());
                if let Some(next_mib) = wasm_memory_fallback_tier(guard.target_memory_mib) {
                    web_sys::console::warn_1(&JsValue::from_str(&format!(
                        "[dl-wasm-linux] {} MiB allocation failed ({detail}); respawning with {next_mib} MiB",
                        guard.target_memory_mib
                    )));
                    let new_epoch = guard.boot_epoch.saturating_add(1);
                    guard.boot_epoch = new_epoch;
                    guard.target_memory_mib = next_mib;
                    guard.oom_retried = true;
                    guard.ssd_backed = false;
                    guard.guest_control_ready = false;
                    guard.probe = ProbePhase::AwaitingVmLoad {
                        deadline: Instant::now() + VM_BOOT_TIMEOUT,
                    };
                    let next = WasmBootProgress {
                        stage: WasmBootStage::StartingVm,
                        percent: wasm_boot_percent(WasmBootStage::StartingVm, 0, 100),
                        loaded_bytes: 0,
                        total_bytes: 0,
                        memory_mib: next_mib as u32,
                        oom_retry: true,
                        first_boot_unpack: false,
                    };
                    guard.boot_progress = next;
                    guard.state = WasmGuestState::Booting(next);
                    guard.state_dirty = true;
                    let options = guard.options.clone();
                    guard.outbound.push_back(OutboundWorkerMsg::RespawnWorker {
                        boot_epoch: new_epoch,
                        options,
                        memory_mib: next_mib,
                        force_reseed: false,
                    });
                } else {
                    fail_guest_locked(
                        &mut guard,
                        format!(
                            "WASM Linux VM ran out of memory at {WASM_GUEST_MIN_MEMORY_MIB} MiB: {detail}"
                        ),
                    );
                }
            }
            "vm_loaded" => {
                if let Ok(stats_val) =
                    js_sys::Reflect::get(data, &JsValue::from_str("storageStats"))
                    && let Some(stats) = StorageStats::from_js(&stats_val)
                {
                    guard.storage_stats = stats;
                }
                let ssd_backed = js_sys::Reflect::get(data, &JsValue::from_str("ssdBacked"))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                guard.ssd_backed = ssd_backed;

                if matches!(guard.probe, ProbePhase::AwaitingVmLoad { .. }) {
                    if !ssd_backed {
                        fail_guest_locked(
                            &mut guard,
                            "32 GiB OPFS virtual SSD requires Dedicated Worker and FileSystemSyncAccessHandle",
                        );
                        // Flush termination below.
                    } else {
                        let snapshot_restored =
                            js_sys::Reflect::get(data, &JsValue::from_str("snapshotRestored"))
                                .ok()
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                        let probe_deadline = Instant::now() + STARTUP_PROBE_TIMEOUT;
                        let ping_nonce = random_u32_nonzero();
                        let next = WasmBootProgress {
                            stage: WasmBootStage::BootingKernel,
                            percent: wasm_boot_percent(WasmBootStage::BootingKernel, 0, 100),
                            loaded_bytes: 0,
                            total_bytes: 0,
                            memory_mib: guard.target_memory_mib as u32,
                            oom_retry: guard.oom_retried,
                            first_boot_unpack: false,
                        };
                        update_boot_progress_locked(&mut guard, true, next);
                        guard.probe = ProbePhase::AwaitingPingAck {
                            deadline: probe_deadline,
                            ping_nonce,
                        };
                        if snapshot_restored {
                            let epoch = guard.boot_epoch;
                            guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                                boot_epoch: epoch,
                                frame: encode_ping_frame(ping_nonce),
                            });
                        }
                    }
                }
            }
            "storage_stats" => {
                if let Ok(stats_val) = js_sys::Reflect::get(data, &JsValue::from_str("stats"))
                    && let Some(stats) = StorageStats::from_js(&stats_val)
                {
                    guard.storage_stats = stats;
                    let _ = maybe_trigger_or_schedule_auto_trim_locked(&mut guard);
                }
            }
            "idle_trim_tick" => {
                guard.idle_trim_timer_armed = false;
                let _ = maybe_trigger_or_schedule_auto_trim_locked(&mut guard);
            }
            "vm_boot_error" | "vm_fault" => {
                let detail = js_sys::Reflect::get(data, &JsValue::from_str("error"))
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_else(|| "WASM Linux VM Worker reported an error".into());
                fail_guest_locked(&mut guard, detail);
            }
            "tool_port_request" => {
                let token = js_sys::Reflect::get(data, &JsValue::from_str("token"))
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_default();
                let line = js_sys::Reflect::get(data, &JsValue::from_str("line"))
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_default();
                let epoch = guard.boot_epoch;
                if let Some(tx) = guard.tool_ports.get(&(epoch, token)) {
                    let _ = tx.send(line);
                }
            }
            "guest_frame" => {
                let tag = js_sys::Reflect::get(data, &JsValue::from_str("tag"))
                    .ok()
                    .and_then(|v| v.as_f64())
                    .map(|n| n as u8)
                    .unwrap_or(0);
                let wire_handle = js_sys::Reflect::get(data, &JsValue::from_str("handleId"))
                    .ok()
                    .and_then(|v| v.as_f64())
                    .map(|n| n as u32)
                    .unwrap_or(0);
                let payload = js_sys::Reflect::get(data, &JsValue::from_str("payload"))
                    .ok()
                    .filter(|v| !v.is_null() && !v.is_undefined())
                    .map(|v| js_sys::Uint8Array::new(&v).to_vec())
                    .unwrap_or_default();
                handle_guest_frame_locked(&mut guard, tag, wire_handle, &payload);
            }
            _ => {}
        }
    }

    let wakers = {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut guard.deferred_wakers)
    };
    flush_outbound(runtime_id, shared);
    for waker in wakers {
        waker.wake();
    }
    if let Some(wake) = wake_cb {
        wake();
    }
}

fn handle_guest_frame_locked(guard: &mut SharedVmState, tag: u8, wire_handle: u32, payload: &[u8]) {
    // 1. Control & Startup Probe frames (`wire_handle == 0` or `PROBE_WIRE_HANDLE`).
    if wire_handle == 0 {
        match tag {
            TAG_BOOT_STAGE if !payload.is_empty() => {
                let sub_pct = payload[0];
                let unpacking = payload.get(1).copied().unwrap_or(0) != 0;
                if sub_pct == 0xFF {
                    if !guard.ssd_reseed_attempted {
                        web_sys::console::warn_1(&JsValue::from_str(
                            "[dl-wasm-linux] Guest ext4 mount failed; respawning with forced SSD re-seed",
                        ));
                        guard.ssd_reseed_attempted = true;
                        let new_epoch = guard.boot_epoch.saturating_add(1);
                        guard.boot_epoch = new_epoch;
                        guard.ssd_backed = false;
                        guard.guest_control_ready = false;
                        guard.probe = ProbePhase::AwaitingVmLoad {
                            deadline: Instant::now() + VM_BOOT_TIMEOUT,
                        };
                        let next = WasmBootProgress {
                            stage: WasmBootStage::PreparingStorage,
                            percent: wasm_boot_percent(WasmBootStage::PreparingStorage, 0, 100),
                            loaded_bytes: 0,
                            total_bytes: 0,
                            memory_mib: guard.target_memory_mib as u32,
                            oom_retry: guard.oom_retried,
                            first_boot_unpack: false,
                        };
                        guard.boot_progress = next;
                        guard.state = WasmGuestState::Booting(next);
                        guard.state_dirty = true;
                        let options = guard.options.clone();
                        let memory_mib = guard.target_memory_mib;
                        guard.outbound.push_back(OutboundWorkerMsg::RespawnWorker {
                            boot_epoch: new_epoch,
                            options,
                            memory_mib,
                            force_reseed: true,
                        });
                    } else {
                        fail_guest_locked(
                            guard,
                            "WASM Linux virtual SSD ext4 mount failed after re-initialization",
                        );
                    }
                } else if matches!(guard.probe, ProbePhase::AwaitingPingAck { .. }) {
                    let next = WasmBootProgress {
                        stage: WasmBootStage::BootingKernel,
                        percent: wasm_boot_percent(
                            WasmBootStage::BootingKernel,
                            u64::from(sub_pct.min(100)),
                            100,
                        ),
                        loaded_bytes: 0,
                        total_bytes: 0,
                        memory_mib: guard.target_memory_mib as u32,
                        oom_retry: guard.oom_retried,
                        first_boot_unpack: unpacking,
                    };
                    update_boot_progress_locked(guard, true, next);
                }
            }
            TAG_READY if payload.len() >= 12 => {
                let nonce = read_u32_le(&payload[0..4]).unwrap_or(0);
                let uid = read_u32_le(&payload[4..8]).unwrap_or(u32::MAX);
                let gid = read_u32_le(&payload[8..12]).unwrap_or(u32::MAX);

                if let ProbePhase::AwaitingPingAck {
                    deadline,
                    ping_nonce,
                } = guard.probe
                    && (nonce == ping_nonce || nonce == 0)
                {
                    if uid != GUEST_ROOT_ID || gid != GUEST_ROOT_ID {
                        fail_guest_locked(
                            guard,
                            format!("WASM Linux guest reported uid={uid} gid={gid}, expected 0:0"),
                        );
                        return;
                    }
                    if nonce == 0 {
                        let next = WasmBootProgress {
                            stage: WasmBootStage::VerifyingRuntime,
                            percent: wasm_boot_percent(WasmBootStage::VerifyingRuntime, 10, 100),
                            loaded_bytes: 0,
                            total_bytes: 0,
                            memory_mib: guard.target_memory_mib as u32,
                            oom_retry: guard.oom_retried,
                            first_boot_unpack: false,
                        };
                        update_boot_progress_locked(guard, true, next);
                        // Cold boot initial announcement: `dl-guestd` owns `/dev/ttyS0` in raw
                        // mode, so send our explicit `TAG_PING` challenge and await its echo.
                        let epoch = guard.boot_epoch;
                        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                            boot_epoch: epoch,
                            frame: encode_ping_frame(ping_nonce),
                        });
                        return;
                    }
                    guard.guest_control_ready = true;
                    flush_pending_home_rpcs_locked(guard);

                    let Ok(probe_nonce) = random_hex_128() else {
                        fail_guest_locked(guard, "Probe randomness unavailable");
                        return;
                    };
                    let switch_nonce = guard.alloc_control_nonce();
                    match encode_switch_workspace_frame(switch_nonce, PROBE_WORKSPACE_NAME) {
                        Ok(frame) => {
                            let epoch = guard.boot_epoch;
                            guard.active_workspace = Some(PROBE_WORKSPACE_NAME.to_owned());
                            guard.probe = ProbePhase::SwitchingProbeWorkspace {
                                deadline,
                                nonce: switch_nonce,
                                probe_nonce,
                            };
                            let next = WasmBootProgress {
                                stage: WasmBootStage::VerifyingRuntime,
                                percent: wasm_boot_percent(
                                    WasmBootStage::VerifyingRuntime,
                                    25,
                                    100,
                                ),
                                loaded_bytes: 0,
                                total_bytes: 0,
                                memory_mib: guard.target_memory_mib as u32,
                                oom_retry: guard.oom_retried,
                                first_boot_unpack: false,
                            };
                            update_boot_progress_locked(guard, true, next);
                            guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                                boot_epoch: epoch,
                                frame,
                            });
                        }
                        Err(err) => {
                            fail_guest_locked(guard, err.to_string());
                        }
                    }
                }
            }
            TAG_WORKSPACE_ACK if payload.len() >= 5 => {
                let nonce = read_u32_le(&payload[0..4]).unwrap_or(0);
                let ok = payload[4] == 1;
                if let ProbePhase::SwitchingProbeWorkspace {
                    deadline,
                    nonce: expected_nonce,
                    ref probe_nonce,
                } = guard.probe
                    && nonce == expected_nonce
                {
                    if !ok {
                        let detail = String::from_utf8_lossy(&payload[5..]);
                        fail_guest_locked(
                            guard,
                            format!(
                                "WASM Linux VM failed to switch /workspace on ext4 SSD: {detail}"
                            ),
                        );
                    } else {
                        let nonce_str = probe_nonce.clone();
                        let script = format!(
                            "test \"$(/bin/busybox id -u 2>/dev/null || id -u)\" = 0 && \
                             test \"$(/bin/busybox id -g 2>/dev/null || id -g)\" = 0 && \
                             test \"$(/dl-bin/uname -m)\" = '{WASM_GUEST_ARCH}' && \
                             test -x /dl-bin/dl-bash && \
                             grep -q ' / ext4 ' /proc/mounts && \
                             grep -q '^/dev/vdb ' /proc/swaps && \
                             ! grep -q 'zram' /proc/swaps && \
                             printf '%s' '{nonce_str}' > /workspace/.dl-probe && \
                             printf '%s' '{nonce_str}' > /root/.dl-probe-home && \
                             /dl-bin/cat /workspace/.dl-probe && \
                             rm -f /root/.dl-probe-home"
                        );
                        let mut argv = vec!["/dl-bin/bash".to_owned()];
                        argv.extend(CommandPath::command_args(script, true));
                        let env = vec![
                            ("PATH".to_owned(), DEFAULT_GUEST_PATH.to_owned()),
                            ("HOME".to_owned(), GUEST_HOME.to_owned()),
                            ("TMPDIR".to_owned(), "/tmp".to_owned()),
                            ("DL_FAST_INPROCESS_BUILTINS".to_owned(), "1".to_owned()),
                        ];
                        match encode_spawn_frame(
                            PROBE_WIRE_HANDLE,
                            false,
                            80,
                            24,
                            WASM_WORKSPACE_MOUNT,
                            &argv,
                            &env,
                        ) {
                            Ok(frame) => {
                                let epoch = guard.boot_epoch;
                                guard.probe = ProbePhase::RunningProbeCommand {
                                    deadline,
                                    probe_nonce: nonce_str,
                                    output_buf: Vec::new(),
                                    spawn_acked: false,
                                };
                                let next = WasmBootProgress {
                                    stage: WasmBootStage::VerifyingRuntime,
                                    percent: wasm_boot_percent(
                                        WasmBootStage::VerifyingRuntime,
                                        50,
                                        100,
                                    ),
                                    loaded_bytes: 0,
                                    total_bytes: 0,
                                    memory_mib: guard.target_memory_mib as u32,
                                    oom_retry: guard.oom_retried,
                                    first_boot_unpack: false,
                                };
                                update_boot_progress_locked(guard, true, next);
                                guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                                    boot_epoch: epoch,
                                    frame,
                                });
                            }
                            Err(err) => {
                                fail_guest_locked(guard, err.to_string());
                            }
                        }
                    }
                }
            }
            TAG_FILE_ACK if payload.len() >= 5 => {
                let nonce = read_u32_le(&payload[0..4]).unwrap_or(0);
                let ok = payload[4] == 1;
                if let ProbePhase::VerifyingOpfsRoundTrip {
                    deadline,
                    nonce: expected_nonce,
                    ref probe_nonce,
                    mut witness,
                } = guard.probe
                    && nonce == expected_nonce
                {
                    let bytes_match = ok
                        && &payload[5..] == probe_nonce.as_bytes()
                        && guard.storage_stats.allocated_bytes > 0;
                    if bytes_match {
                        witness.workspace_mounted = true;
                        let trim_nonce = guard.alloc_control_nonce();
                        let epoch = guard.boot_epoch;
                        guard.probe = ProbePhase::VerifyingTrim {
                            deadline,
                            nonce: trim_nonce,
                            witness,
                        };
                        let next = WasmBootProgress {
                            stage: WasmBootStage::VerifyingRuntime,
                            percent: wasm_boot_percent(WasmBootStage::VerifyingRuntime, 90, 100),
                            loaded_bytes: 0,
                            total_bytes: 0,
                            memory_mib: guard.target_memory_mib as u32,
                            oom_retry: guard.oom_retried,
                            first_boot_unpack: false,
                        };
                        update_boot_progress_locked(guard, true, next);
                        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                            boot_epoch: epoch,
                            frame: encode_trim_fs_frame(trim_nonce),
                        });
                    } else {
                        fail_guest_locked(
                            guard,
                            "WASM Linux /workspace marker did not persist across OPFS ext4 round-trip",
                        );
                    }
                }
            }
            TAG_TRIM_ACK if payload.len() >= 5 => {
                let nonce = read_u32_le(&payload[0..4]).unwrap_or(0);
                let ok = payload[4] == 1;
                if let ProbePhase::VerifyingTrim {
                    nonce: expected_nonce,
                    mut witness,
                    ..
                } = guard.probe
                    && nonce == expected_nonce
                {
                    if ok {
                        witness.trim_supported = true;
                        if witness.verified() {
                            let epoch = guard.boot_epoch;
                            let now = Instant::now();
                            guard.last_activity_at = now;
                            guard.last_trim_at = now;
                            guard.probe = ProbePhase::Settled;
                            guard.state = WasmGuestState::Ready(witness);
                            guard.ready_flag.store(true, Ordering::Release);
                            guard.state_dirty = true;
                            guard
                                .outbound
                                .push_back(OutboundWorkerMsg::MarkSsdVerified {
                                    boot_epoch: epoch,
                                });
                            guard
                                .outbound
                                .push_back(OutboundWorkerMsg::FlushAfterTrim { boot_epoch: epoch });
                        } else {
                            fail_guest_locked(
                                guard,
                                "WASM Linux startup probe witness was incomplete",
                            );
                        }
                    } else {
                        fail_guest_locked(
                            guard,
                            "WASM Linux FITRIM discard doorbell verification failed",
                        );
                    }
                    return;
                }
                if guard.pending_auto_trim_nonce == Some(nonce) {
                    guard.pending_auto_trim_nonce = None;
                    guard.trim_in_progress = false;
                    guard.last_trim_at = Instant::now();
                    if ok {
                        let epoch = guard.boot_epoch;
                        guard
                            .outbound
                            .push_back(OutboundWorkerMsg::FlushAfterTrim { boot_epoch: epoch });
                    }
                }
            }
            TAG_DIRS_ACK if payload.len() >= 5 => {
                let nonce = read_u32_le(&payload[0..4]).unwrap_or(0);
                let ok = payload[4] == 1;
                let text = String::from_utf8_lossy(&payload[5..]);
                if let Some(waiter) = guard.home_list_waiters.remove(&nonce) {
                    let result = if ok {
                        let dirs = if text.is_empty() {
                            Vec::new()
                        } else {
                            text.split('\n')
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                                .collect()
                        };
                        Ok(dirs)
                    } else {
                        Err(anyhow::anyhow!(if text.is_empty() {
                            "Guest directory listing failed".to_owned()
                        } else {
                            text.into_owned()
                        }))
                    };
                    stash_waiter_result(waiter, result, &mut guard.deferred_wakers);
                }
            }
            TAG_MKDIR_ACK if payload.len() >= 5 => {
                let nonce = read_u32_le(&payload[0..4]).unwrap_or(0);
                let ok = payload[4] == 1;
                let text = String::from_utf8_lossy(&payload[5..]);
                if let Some(waiter) = guard.home_mkdir_waiters.remove(&nonce) {
                    let result = if ok {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!(if text.is_empty() {
                            "Guest directory creation failed".to_owned()
                        } else {
                            text.into_owned()
                        }))
                    };
                    stash_waiter_result(waiter, result, &mut guard.deferred_wakers);
                }
            }
            TAG_SYNC_ACK => {
                // Guest VFS sync completed prior to workspace symlink swap.
            }
            _ => {}
        }
        return;
    }

    if wire_handle == PROBE_WIRE_HANDLE {
        match &mut guard.probe {
            ProbePhase::RunningProbeCommand {
                deadline,
                probe_nonce,
                output_buf,
                spawn_acked,
            } => match tag {
                TAG_SPAWN_ACK => {
                    let ok = payload.first().copied() == Some(1);
                    if ok {
                        *spawn_acked = true;
                    } else {
                        let msg = payload
                            .get(5..)
                            .map(|b| String::from_utf8_lossy(b).into_owned())
                            .unwrap_or_default();
                        fail_guest_locked(
                            guard,
                            format!(
                                "WASM Linux startup probe failed to launch /dl-bin/bash: {msg}"
                            ),
                        );
                    }
                }
                TAG_OUTPUT => {
                    if let Some(bytes) = payload.get(1..) {
                        output_buf.extend_from_slice(bytes);
                    }
                }
                TAG_EXIT => {
                    let kind = payload.first().copied().unwrap_or(u8::MAX);
                    let code = payload.get(1..5).and_then(read_i32_le).unwrap_or(-1);
                    let ok_output = *spawn_acked && output_buf.as_slice() == probe_nonce.as_bytes();
                    let ok_exit = kind == 0 && code == 0;
                    if ok_output && ok_exit {
                        let deadline_copy = *deadline;
                        let nonce_copy = probe_nonce.clone();
                        let witness = WasmGuestWitness {
                            arch_x86_64: true,
                            workspace_mounted: false,
                            shell_responsive: true,
                            exit_framed: true,
                            ssd_mounted: true,
                            trim_supported: false,
                        };
                        let read_nonce = guard.alloc_control_nonce();
                        let epoch = guard.boot_epoch;
                        match encode_read_file_frame(read_nonce, true, "/workspace/.dl-probe") {
                            Ok(frame) => {
                                guard.probe = ProbePhase::VerifyingOpfsRoundTrip {
                                    deadline: deadline_copy,
                                    nonce: read_nonce,
                                    probe_nonce: nonce_copy,
                                    witness,
                                };
                                let next = WasmBootProgress {
                                    stage: WasmBootStage::VerifyingRuntime,
                                    percent: wasm_boot_percent(
                                        WasmBootStage::VerifyingRuntime,
                                        75,
                                        100,
                                    ),
                                    loaded_bytes: 0,
                                    total_bytes: 0,
                                    memory_mib: guard.target_memory_mib as u32,
                                    oom_retry: guard.oom_retried,
                                    first_boot_unpack: false,
                                };
                                update_boot_progress_locked(guard, true, next);
                                guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                                    boot_epoch: epoch,
                                    frame,
                                });
                            }
                            Err(err) => {
                                fail_guest_locked(guard, err.to_string());
                            }
                        }
                    } else {
                        let output_len = output_buf.len();
                        fail_guest_locked(
                            guard,
                            format!(
                                "WASM Linux startup probe failed (kind={kind}, code={code}, output_len={output_len})"
                            ),
                        );
                    }
                }
                _ => {}
            },
            _ => {}
        }
        return;
    }

    // 2. User/Model multiplexed handle frames (`wire_handle >= FIRST_USER_WIRE_HANDLE`).
    let epoch = guard.boot_epoch;
    let Some(session_id) = guard.wire_to_session.get(&(epoch, wire_handle)).cloned() else {
        return;
    };
    let mut close_port_token = None;
    let mut drop_wire_mapping = false;
    let mut handle_exited = false;

    if let Some(entry) = guard.handles.get_mut(&session_id) {
        if entry.revoked || entry.fence.boot_epoch != epoch {
            drop_wire_mapping = true;
        } else {
            let mut log = entry.log.lock().unwrap_or_else(|e| e.into_inner());
            match tag {
                TAG_SPAWN_ACK => {
                    let ok = payload.first().copied() == Some(1);
                    if ok {
                        if log.status == TerminalStatus::Starting {
                            log.status = TerminalStatus::Running;
                        }
                    } else {
                        let errno_val = payload.get(1..5).and_then(read_i32_le).unwrap_or(0);
                        let msg = payload
                            .get(5..)
                            .map(|b| String::from_utf8_lossy(b).into_owned())
                            .unwrap_or_default();
                        log.status = TerminalStatus::Failed;
                        log.incomplete = true;
                        log.error = Some(format!(
                            "Guest command startup failed (errno {errno_val}): {msg}"
                        ));
                        close_port_token = entry.port_token.take();
                        drop_wire_mapping = true;
                        handle_exited = true;
                    }
                }
                TAG_INPUT_ACK if payload.len() >= 9 => {
                    let seq = read_u32_le(&payload[0..4]).unwrap_or(0);
                    let ok = payload[4] == 1;
                    let err_code = read_i32_le(&payload[5..9]).unwrap_or(0);
                    let msg = String::from_utf8_lossy(&payload[9..]).into_owned();
                    if log.pending_input_seq == Some(seq)
                        && matches!(log.input, Some(InputStatus::Pending))
                    {
                        log.pending_input_seq = None;
                        log.input = Some(if ok {
                            InputStatus::Sent
                        } else {
                            InputStatus::Failed(if msg.is_empty() {
                                format!("Input failed (errno {err_code})")
                            } else {
                                format!("Input may have been partially sent: {msg}")
                            })
                        });
                    }
                }
                TAG_OUTPUT => {
                    if !log.finished() {
                        if log.status == TerminalStatus::Starting {
                            log.status = TerminalStatus::Running;
                        }
                        if let Some(bytes) = payload.get(1..) {
                            log.stream.append(bytes);
                        }
                    }
                }
                TAG_EXIT if payload.len() >= 5 => {
                    // `dl-guestd` guarantees `TAG_EXIT` arrives strictly after all
                    // stdout/stderr/PTY `TAG_OUTPUT` chunks have been emitted at EOF.
                    let kind = payload[0];
                    let value = read_i32_le(&payload[1..5]).unwrap_or(1);
                    log.exit = Some(if kind == 1 {
                        GuestExit::Signal(value)
                    } else {
                        GuestExit::Code(value)
                    });
                    if matches!(log.input, Some(InputStatus::Pending)) {
                        log.pending_input_seq = None;
                        log.input = Some(InputStatus::Failed(
                            "Terminal exited before input delivery was confirmed".into(),
                        ));
                    }
                    log.status = TerminalStatus::Exited;
                    close_port_token = entry.port_token.take();
                    drop_wire_mapping = true;
                    handle_exited = true;
                }
                _ => {}
            }
        }
    }

    if drop_wire_mapping {
        guard.wire_to_session.remove(&(epoch, wire_handle));
    }
    if let Some(token) = close_port_token {
        guard.tool_ports.remove(&(epoch, token.clone()));
        guard.outbound.push_back(OutboundWorkerMsg::PortClose {
            boot_epoch: epoch,
            token,
        });
    }
    if handle_exited {
        note_guest_activity_idle_check_locked(guard);
    }
}

fn host_post_message(host: &JsVmHost, msg: &JsValue) {
    match &host.transport {
        JsVmHostTransport::Iframe { port1, .. } => {
            let _ = port1.post_message(msg);
        }
        JsVmHostTransport::Worker { worker, .. } => {
            let _ = worker.post_message(msg);
        }
    }
}

fn spawn_js_vm_host(
    runtime_id: u64,
    host_html_url: &str,
    worker_url: &str,
    shared: Arc<Mutex<SharedVmState>>,
) -> Result<()> {
    let shared_msg = Arc::clone(&shared);
    let on_message =
        Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |event: web_sys::MessageEvent| {
            let data = event.data();
            handle_worker_message(runtime_id, &shared_msg, &data);
        });

    let shared_err = Arc::clone(&shared);
    let on_error = Closure::<dyn FnMut(web_sys::Event)>::new(move |_event: web_sys::Event| {
        let (wake, wakers) = {
            let mut guard = shared_err.lock().unwrap_or_else(|e| e.into_inner());
            fail_guest_locked(&mut guard, "WASM Linux VM host crashed or failed to load");
            (
                guard.wake.clone(),
                std::mem::take(&mut guard.deferred_wakers),
            )
        };
        flush_outbound(runtime_id, &shared_err);
        for waker in wakers {
            waker.wake();
        }
        if let Some(w) = wake {
            w();
        }
    });

    let worker_attempt = (|| -> Result<JsVmHostTransport> {
        let opts = web_sys::WorkerOptions::new();
        opts.set_name("dl-vm-worker");
        opts.set_type(web_sys::WorkerType::Classic);
        let worker = web_sys::Worker::new_with_options(worker_url, &opts).map_err(|err| {
            let detail = err.as_string().unwrap_or_else(|| format!("{err:?}"));
            anyhow::anyhow!("Could not spawn WASM Linux VM Worker: {detail}")
        })?;
        worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        worker.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        Ok(JsVmHostTransport::Worker {
            worker,
            _on_error: on_error,
        })
    })();

    let transport = match worker_attempt {
        Ok(worker_transport) => worker_transport,
        Err(worker_err) => {
            if let Some(body) = web_sys::window()
                .and_then(|win| win.document())
                .and_then(|doc| doc.body())
            {
                let doc = web_sys::window()
                    .and_then(|win| win.document())
                    .context("Document unavailable for WASM Linux VM host iframe")?;
                let channel = web_sys::MessageChannel::new().map_err(|err| {
                    anyhow::anyhow!("Could not create VM MessageChannel: {err:?}")
                })?;
                let port1 = channel.port1();
                let port2 = channel.port2();
                port1.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
                port1.start();

                let iframe: web_sys::HtmlIFrameElement = doc
                    .create_element("iframe")
                    .map_err(|err| anyhow::anyhow!("Could not create VM host iframe: {err:?}"))?
                    .dyn_into()
                    .map_err(|_| anyhow::anyhow!("Created VM host element is not an iframe"))?;
                let _ = iframe.set_attribute("style", "display:none;width:0;height:0;border:0");
                let _ = iframe.set_attribute("aria-hidden", "true");
                let _ = iframe.set_attribute("tabindex", "-1");

                let pending_port2 = Rc::new(RefCell::new(Some(port2)));
                let iframe_for_load = iframe.clone();
                let on_load =
                    Closure::<dyn FnMut(web_sys::Event)>::new(move |_event: web_sys::Event| {
                        let Some(content_win) = iframe_for_load.content_window() else {
                            return;
                        };
                        if content_win
                            .location()
                            .href()
                            .ok()
                            .is_some_and(|href| href == "about:blank")
                        {
                            return;
                        }
                        let Some(port) = pending_port2.borrow_mut().take() else {
                            return;
                        };
                        let bind_msg = js_sys::Object::new();
                        set_str(&bind_msg, "type", "__dl_bind_port__");
                        let transfer = js_sys::Array::of1(&port);
                        let _ = content_win.post_message_with_transfer(&bind_msg, "*", &transfer);
                    });
                let shared_iframe_err = Arc::clone(&shared);
                let on_iframe_error =
                    Closure::<dyn FnMut(web_sys::Event)>::new(move |_event: web_sys::Event| {
                        let (wake, wakers) = {
                            let mut guard =
                                shared_iframe_err.lock().unwrap_or_else(|e| e.into_inner());
                            fail_guest_locked(
                                &mut guard,
                                "WASM Linux VM host crashed or failed to load",
                            );
                            (
                                guard.wake.clone(),
                                std::mem::take(&mut guard.deferred_wakers),
                            )
                        };
                        flush_outbound(runtime_id, &shared_iframe_err);
                        for waker in wakers {
                            waker.wake();
                        }
                        if let Some(w) = wake {
                            w();
                        }
                    });
                iframe.set_onload(Some(on_load.as_ref().unchecked_ref()));
                iframe.set_onerror(Some(on_iframe_error.as_ref().unchecked_ref()));

                let sep = if host_html_url.contains('?') {
                    '&'
                } else {
                    '?'
                };
                let encoded_script = String::from(js_sys::encode_uri_component(worker_url));
                let src_url = format!("{host_html_url}{sep}script={encoded_script}");
                iframe.set_src(&src_url);
                let node: &web_sys::Node = iframe.as_ref();
                body.append_child(node)
                    .map_err(|err| anyhow::anyhow!("Could not attach VM host iframe: {err:?}"))?;

                JsVmHostTransport::Iframe {
                    iframe,
                    port1,
                    _on_load: on_load,
                    _on_error: on_iframe_error,
                }
            } else {
                return Err(worker_err);
            }
        }
    };

    JS_HOSTS.with(|map| {
        map.borrow_mut().insert(
            runtime_id,
            JsVmHost {
                transport,
                _on_message: on_message,
            },
        );
    });
    Ok(())
}

fn terminate_js_host(hosts: &mut BTreeMap<u64, JsVmHost>, runtime_id: u64) {
    if let Some(js) = hosts.remove(&runtime_id) {
        match js.transport {
            JsVmHostTransport::Iframe { iframe, port1, .. } => {
                port1.set_onmessage(None);
                port1.close();
                iframe.set_onload(None);
                iframe.set_onerror(None);
                // Blank & detach the iframe so the browser immediately
                // destroys all child `em-pthread` Workers and frees
                // `SharedArrayBuffer` memory.
                iframe.set_src("about:blank");
                iframe.remove();
            }
            JsVmHostTransport::Worker { worker, .. } => {
                worker.set_onmessage(None);
                worker.set_onerror(None);
                worker.terminate();
            }
        }
    }
}

fn post_boot_msg(
    js: &JsVmHost,
    boot_epoch: u64,
    options: &WasmTerminalOptions,
    memory_mib: usize,
    force_reseed: bool,
) {
    let relay = select_wasm_network_relay(
        options.network_enabled,
        options.network_relay_url.as_deref(),
        Some(DEFAULT_WASM_NETWORK_RELAY_URL),
    );
    let cfg = js_sys::Object::new();
    set_opt_str(
        &cfg,
        "opfsDiskWorkerUrl",
        options.opfs_disk_worker_url.as_deref(),
    );
    set_str(&cfg, "qemuJsUrl", &options.qemu_js_url);
    set_str(&cfg, "qemuWasmUrl", &options.qemu_wasm_url);
    set_opt_str(&cfg, "fzstdUrl", options.fzstd_js_url.as_deref());
    set_opt_str(&cfg, "biosUrl", options.bios_url.as_deref());
    set_opt_str(&cfg, "vgaBiosUrl", options.vga_bios_url.as_deref());
    set_opt_str(&cfg, "kvmVapicUrl", options.kvm_vapic_url.as_deref());
    set_opt_str(
        &cfg,
        "linuxbootDmaUrl",
        options.linuxboot_dma_url.as_deref(),
    );
    set_opt_str(&cfg, "efiVirtioUrl", options.efi_virtio_url.as_deref());
    set_opt_str(&cfg, "bzimageUrl", options.bzimage_url.as_deref());
    set_opt_str(&cfg, "initrdUrl", options.initrd_url.as_deref());
    set_opt_str(&cfg, "ssdSeedUrl", options.ssd_seed_url.as_deref());
    set_opt_str(&cfg, "dlBashUrl", options.dl_bash_url.as_deref());
    set_opt_str(&cfg, "networkRelayUrl", relay.as_deref());
    set_u64(&cfg, "cpuCores", WASM_GUEST_CPU_CORES as u64);
    set_u64(&cfg, "memoryMiB", memory_mib as u64);
    set_u64(&cfg, "minMemoryMiB", WASM_GUEST_MIN_MEMORY_MIB as u64);
    set_u64(&cfg, "swapMiB", WASM_GUEST_SWAP_MIB as u64);
    let _ = js_sys::Reflect::set(
        &cfg,
        &JsValue::from_str("zramEnabled"),
        &JsValue::from_bool(WASM_GUEST_ZRAM_ENABLED),
    );
    let _ = js_sys::Reflect::set(
        &cfg,
        &JsValue::from_str("forceReseed"),
        &JsValue::from_bool(force_reseed),
    );
    set_u64(&cfg, "diskGiB", WASM_GUEST_DISK_GIB);
    set_u64(&cfg, "diskChunkMiB", WASM_GUEST_DISK_CHUNK_MIB);
    set_str(&cfg, "opfsRootDir", &options.opfs_root_dir);
    if !options.asset_sizes.is_empty() {
        let sizes_obj = js_sys::Object::new();
        for (k, v) in &options.asset_sizes {
            set_u64(&sizes_obj, k, *v);
        }
        let _ = js_sys::Reflect::set(&cfg, &JsValue::from_str("assetSizes"), &sizes_obj);
    }

    let msg = js_sys::Object::new();
    set_str(&msg, "op", "boot");
    set_u64(&msg, "bootEpoch", boot_epoch);
    let _ = js_sys::Reflect::set(&msg, &JsValue::from_str("config"), &cfg);
    host_post_message(js, &msg);
}

fn flush_outbound(runtime_id: u64, shared: &Arc<Mutex<SharedVmState>>) {
    let messages: Vec<OutboundWorkerMsg> = {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.outbound.drain(..).collect()
    };
    if messages.is_empty() {
        return;
    }

    for item in messages {
        match item {
            OutboundWorkerMsg::Terminate => {
                JS_HOSTS.with(|map| {
                    let mut hosts = map.borrow_mut();
                    terminate_js_host(&mut hosts, runtime_id);
                });
                break;
            }
            OutboundWorkerMsg::Boot {
                boot_epoch,
                options,
                memory_mib,
                force_reseed,
            } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        post_boot_msg(js, boot_epoch, &options, memory_mib, force_reseed);
                    }
                });
            }
            OutboundWorkerMsg::RespawnWorker {
                boot_epoch,
                options,
                memory_mib,
                force_reseed,
            } => {
                // Drop JS_HOSTS RefMut before spawn_js_vm_host borrows it mutably.
                JS_HOSTS.with(|map| {
                    let mut hosts = map.borrow_mut();
                    terminate_js_host(&mut hosts, runtime_id);
                });
                match spawn_js_vm_host(
                    runtime_id,
                    &options.vm_host_html_url,
                    &options.worker_script_url,
                    Arc::clone(shared),
                ) {
                    Ok(()) => {
                        JS_HOSTS.with(|map| {
                            let hosts = map.borrow();
                            if let Some(js) = hosts.get(&runtime_id) {
                                post_boot_msg(js, boot_epoch, &options, memory_mib, force_reseed);
                            }
                        });
                    }
                    Err(err) => {
                        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                        fail_guest_locked(&mut guard, err.to_string());
                        JS_HOSTS.with(|map| {
                            let mut hosts = map.borrow_mut();
                            terminate_js_host(&mut hosts, runtime_id);
                        });
                        break;
                    }
                }
            }
            OutboundWorkerMsg::MarkSsdVerified { boot_epoch } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        let msg = js_sys::Object::new();
                        set_str(&msg, "op", "mark_ssd_verified");
                        set_u64(&msg, "bootEpoch", boot_epoch);
                        host_post_message(js, &msg);
                    }
                });
            }
            OutboundWorkerMsg::GetStorageStats { boot_epoch } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        let msg = js_sys::Object::new();
                        set_str(&msg, "op", "get_storage_stats");
                        set_u64(&msg, "bootEpoch", boot_epoch);
                        host_post_message(js, &msg);
                    }
                });
            }
            OutboundWorkerMsg::FlushAfterTrim { boot_epoch } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        let msg = js_sys::Object::new();
                        set_str(&msg, "op", "flush_after_trim");
                        set_u64(&msg, "bootEpoch", boot_epoch);
                        host_post_message(js, &msg);
                    }
                });
            }
            OutboundWorkerMsg::ScheduleIdleTrimTick {
                boot_epoch,
                delay_ms,
            } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        let msg = js_sys::Object::new();
                        set_str(&msg, "op", "schedule_idle_trim_ping");
                        set_u64(&msg, "bootEpoch", boot_epoch);
                        set_u64(&msg, "delayMs", delay_ms);
                        host_post_message(js, &msg);
                    }
                });
            }
            OutboundWorkerMsg::GuestFrame { boot_epoch, frame } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        let msg = js_sys::Object::new();
                        set_str(&msg, "op", "guest_frame");
                        set_u64(&msg, "bootEpoch", boot_epoch);
                        let arr = js_sys::Uint8Array::from(frame.as_slice());
                        let _ = js_sys::Reflect::set(&msg, &JsValue::from_str("frame"), &arr);
                        host_post_message(js, &msg);
                    }
                });
            }
            OutboundWorkerMsg::PortOpen {
                boot_epoch,
                token,
                commands,
            } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        let msg = js_sys::Object::new();
                        set_str(&msg, "op", "port_open");
                        set_u64(&msg, "bootEpoch", boot_epoch);
                        set_str(&msg, "token", &token);
                        let arr = js_sys::Array::new();
                        for cmd in commands {
                            arr.push(&JsValue::from_str(&cmd));
                        }
                        let _ = js_sys::Reflect::set(&msg, &JsValue::from_str("commands"), &arr);
                        host_post_message(js, &msg);
                    }
                });
            }
            OutboundWorkerMsg::PortResponse {
                boot_epoch,
                token,
                line,
            } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        let msg = js_sys::Object::new();
                        set_str(&msg, "op", "port_response");
                        set_u64(&msg, "bootEpoch", boot_epoch);
                        set_str(&msg, "token", &token);
                        set_str(&msg, "line", &line);
                        host_post_message(js, &msg);
                    }
                });
            }
            OutboundWorkerMsg::PortClose { boot_epoch, token } => {
                JS_HOSTS.with(|map| {
                    let hosts = map.borrow();
                    if let Some(js) = hosts.get(&runtime_id) {
                        let msg = js_sys::Object::new();
                        set_str(&msg, "op", "port_close");
                        set_u64(&msg, "bootEpoch", boot_epoch);
                        set_str(&msg, "token", &token);
                        host_post_message(js, &msg);
                    }
                });
            }
        }
    }
}

fn set_str(obj: &js_sys::Object, key: &str, value: &str) {
    let _ = js_sys::Reflect::set(obj, &JsValue::from_str(key), &JsValue::from_str(value));
}

fn set_opt_str(obj: &js_sys::Object, key: &str, value: Option<&str>) {
    if let Some(v) = value {
        set_str(obj, key, v);
    }
}

fn set_u64(obj: &js_sys::Object, key: &str, value: u64) {
    let _ = js_sys::Reflect::set(
        obj,
        &JsValue::from_str(key),
        &JsValue::from_f64(value as f64),
    );
}

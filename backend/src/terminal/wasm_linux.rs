//! Hidden-iframe / Web Worker `qemu-system-x86_64.wasm` Linux terminal runtime (`DL.Terminal` `HostPlatform.wasm`).
//!
//! Formal contract mapping (`backend/lean/DL/Terminal.lean`):
//! - `wasmGuestArch` (`"x86_64"`), `wasmGuestCpuCores` (`2`), `wasmGuestMemoryMiB` (`512`).
//! - `wasmWorkspaceMount` (`"/workspace"`): active Session OPFS directory mounted
//!   into the guest via `virtio-9p` (`cache=none`, symlinked from `/mnt/host9p/workspace`).
//! - `guestHome` (`"/root"`) and `guestRootId` (`0`): persistent guest home in OPFS
//!   `linux-home/`, verified for virtual UID/GID `0` before enabling launches.
//! - `wasmIsolationReady`, `wasmGuestLaunch`, and `WasmGuestAssumptions` (`isolationWitness`,
//!   `bootWitness`): `worker_booted` becomes `true` if and only if Cross-Origin Isolation
//!   is active (`SharedArrayBuffer` available) and the startup probe establishes all four
//!   conjuncts: `arch_x86_64 && workspace_mounted && shell_responsive && exit_framed`.
//! - `selectWasmNetworkRelay`: bridges guest `virtio-net-pci` via WISP v1 relay when
//!   enabled (defaulting to `DEFAULT_WASM_NETWORK_RELAY_URL`) and disables outbound relay
//!   when `network_enabled == false`.
//! - `PlatformAssumptions`: 16-handle multiplexed binary framing over `/dev/ttyS0`
//!   (`dl-guestd`) providing independent anonymous pipes (`tty = false`) and real
//!   Linux kernel Unix98 PTYs (`tty = true`), immediate `TAG_OUTPUT` relay, cooked
//!   `n_tty` input acknowledgement, and EOF-before-`TAG_EXIT` draining.
//! - `ArchiveAssumptions` (`noChildAccess`): captured output streams reside strictly
//!   in host WASM memory (`HostMemorySpool`), unreachable from the guest VM.
//! - `(generation, core, actor, boot_epoch)` fencing: revoking a handle or rebooting
//!   the coordinator sends `TAG_KILL` (`kill(-pgid, SIGKILL)`), tears down any launch-scoped
//!   `/dl-port/<token>`, removes the hidden iframe to terminate all `em-pthread` workers,
//!   and drops late frames from superseded epochs.

#![cfg(target_family = "wasm")]

use super::{Owner, TerminalOutput, TerminalOutputPage, TerminalStatus};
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
pub const WASM_GUEST_MEMORY_MIB: usize = 512;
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

const TAG_READY: u8 = 0x80;
const TAG_SPAWN_ACK: u8 = 0x81;
const TAG_INPUT_ACK: u8 = 0x82;
const TAG_OUTPUT: u8 = 0x83;
const TAG_EXIT: u8 = 0x84;
const TAG_SYNC_ACK: u8 = 0x85;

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
}

impl WasmGuestWitness {
    /// `WasmGuestAssumptions.bootWitness`: all 4 conjuncts must hold before
    /// `worker_booted` may claim `true`.
    pub const fn verified(&self) -> bool {
        self.arch_x86_64 && self.workspace_mounted && self.shell_responsive && self.exit_framed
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
    pub dl_bash_url: Option<String>,
    pub network_enabled: bool,
    pub network_relay_url: Option<String>,
    pub opfs_root_dir: String,
}

impl Default for WasmTerminalOptions {
    fn default() -> Self {
        Self {
            vm_host_html_url: "./dl-vm-host.html".into(),
            worker_script_url: "./dl-vm-worker.js".into(),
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
            dl_bash_url: None,
            network_enabled: true,
            network_relay_url: Some(DEFAULT_WASM_NETWORK_RELAY_URL.into()),
            opfs_root_dir: "daat-locus-v1".into(),
        }
    }
}

/// Observable lifecycle state of the embedded 64-bit `x86_64` Linux VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WasmGuestState {
    Booting,
    Probing,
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

fn read_u32_le(bytes: &[u8]) -> Option<u32> {
    let arr: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

fn read_i32_le(bytes: &[u8]) -> Option<i32> {
    let arr: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    Some(i32::from_le_bytes(arr))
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

fn resolve_waiter<T>(
    waiter: Arc<Mutex<(Option<Result<T>>, Option<std::task::Waker>)>>,
    result: Result<T>,
) {
    let waker = {
        let mut guard = waiter.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = Some(result);
        guard.1.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

enum OutboundWorkerMsg {
    Boot {
        boot_epoch: u64,
        options: WasmTerminalOptions,
    },
    SwitchWorkspace {
        boot_epoch: u64,
        req_id: u64,
        workspace_dir: String,
    },
    ReadWorkspaceFile {
        boot_epoch: u64,
        req_id: u64,
        workspace_dir: String,
        rel_path: String,
    },
    ListHomeDirs {
        req_id: u64,
        rel_path: String,
        opfs_root_dir: String,
    },
    CreateHomeDir {
        req_id: u64,
        rel_path: String,
        opfs_root_dir: String,
    },
    GuestFrame {
        boot_epoch: u64,
        frame: Vec<u8>,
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
        req_id: u64,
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
        req_id: u64,
        probe_nonce: String,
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
    boot_epoch: u64,
    ready_flag: Arc<AtomicBool>,
    state: WasmGuestState,
    probe: ProbePhase,
    state_dirty: bool,
    next_req_id: u64,
    next_wire_handle: u32,
    next_serial: u64,
    active_workspace: Option<String>,
    spool: HostMemorySpool,
    handles: BTreeMap<String, LiveHandleEntry>,
    wire_to_session: BTreeMap<(u64, u32), String>,
    archives: BTreeMap<String, ArchivedEntry>,
    tool_ports: BTreeMap<(u64, String), mpsc::Sender<String>>,
    home_list_waiters: BTreeMap<u64, ReplyWaiter<Vec<String>>>,
    home_mkdir_waiters: BTreeMap<u64, ReplyWaiter<()>>,
    deferred_wakers: Vec<std::task::Waker>,
    outbound: VecDeque<OutboundWorkerMsg>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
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

        let (initial_state, initial_probe, dirty) = if isolated {
            (
                WasmGuestState::Booting,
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

        let mut shared_state = SharedVmState {
            options: options.clone(),
            boot_epoch,
            ready_flag: Arc::clone(&ready_flag),
            state: initial_state,
            probe: initial_probe,
            state_dirty: dirty,
            next_req_id: 1,
            next_wire_handle: FIRST_USER_WIRE_HANDLE,
            next_serial: 0,
            active_workspace: None,
            spool: HostMemorySpool::default(),
            handles: BTreeMap::new(),
            wire_to_session: BTreeMap::new(),
            archives: BTreeMap::new(),
            tool_ports: BTreeMap::new(),
            home_list_waiters: BTreeMap::new(),
            home_mkdir_waiters: BTreeMap::new(),
            deferred_wakers: Vec::new(),
            outbound: VecDeque::new(),
            wake: None,
        };
        if isolated {
            shared_state.outbound.push_back(OutboundWorkerMsg::Boot {
                boot_epoch,
                options: options.clone(),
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

    /// List subdirectories under `/root/<rel_path>` inside the Linux VM (or OPFS `linux-home/`).
    pub fn list_home_dirs(&self, rel_path: &str) -> WasmReplyFuture<Vec<String>> {
        let Ok(clean) = normalize_home_subpath(rel_path, false) else {
            return WasmReplyFuture::failed(anyhow::anyhow!("Invalid guest directory"));
        };
        if !JS_HOSTS.with(|map| map.borrow().contains_key(&self.runtime_id)) {
            return WasmReplyFuture::failed(anyhow::anyhow!("WASM Linux VM host is unavailable"));
        }
        let (future, waiter) = WasmReplyFuture::pending();
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.next_req_id += 1;
            let req_id = guard.next_req_id;
            let opfs_root_dir = guard.options.opfs_root_dir.clone();
            guard.home_list_waiters.insert(req_id, waiter);
            guard.outbound.push_back(OutboundWorkerMsg::ListHomeDirs {
                req_id,
                rel_path: clean,
                opfs_root_dir,
            });
        }
        flush_outbound(self.runtime_id, &self.shared);
        future
    }

    /// Create a directory at `/root/<rel_path>` inside the Linux VM (and persist to OPFS `linux-home/`).
    pub fn create_home_dir(&self, rel_path: &str) -> WasmReplyFuture<()> {
        let Ok(clean) = normalize_home_subpath(rel_path, true) else {
            return WasmReplyFuture::failed(anyhow::anyhow!("Invalid directory name"));
        };
        if !JS_HOSTS.with(|map| map.borrow().contains_key(&self.runtime_id)) {
            return WasmReplyFuture::failed(anyhow::anyhow!("WASM Linux VM host is unavailable"));
        }
        let (future, waiter) = WasmReplyFuture::pending();
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.next_req_id += 1;
            let req_id = guard.next_req_id;
            let opfs_root_dir = guard.options.opfs_root_dir.clone();
            guard.home_mkdir_waiters.insert(req_id, waiter);
            guard.outbound.push_back(OutboundWorkerMsg::CreateHomeDir {
                req_id,
                rel_path: clean,
                opfs_root_dir,
            });
        }
        flush_outbound(self.runtime_id, &self.shared);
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
    /// and the VM booted and passed all four `WasmGuestAssumptions` startup probe checks.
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
                WasmGuestState::Booting | WasmGuestState::Probing
            )
    }

    pub fn status(&self) -> WasmGuestState {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state
            .clone()
    }

    /// Poll startup probe timeout & drain dirty transition bit (`Host::poll_probe`).
    pub fn poll_probe(&self) -> bool {
        let mut terminate = false;
        let mut wakers = Vec::new();
        let changed = {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            let timed_out = match &guard.probe {
                ProbePhase::AwaitingVmLoad { deadline }
                | ProbePhase::AwaitingPingAck { deadline, .. }
                | ProbePhase::SwitchingProbeWorkspace { deadline, .. }
                | ProbePhase::RunningProbeCommand { deadline, .. }
                | ProbePhase::VerifyingOpfsRoundTrip { deadline, .. } => {
                    Instant::now() >= *deadline
                }
                ProbePhase::Settled => false,
            };
            if timed_out {
                fail_guest_locked(
                    &mut guard,
                    "WASM Linux VM startup probe timed out before reaching a verified shell",
                );
                wakers = std::mem::take(&mut guard.deferred_wakers);
                terminate = true;
            }
            std::mem::replace(&mut guard.state_dirty, false)
        };
        if terminate {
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
                // Switching `/workspace` mount in the shared guest fences any
                // still-live handles that were bound to the prior workspace directory.
                fence_locked(&mut guard, |_, _, ws| ws == workspace_spec);
                guard.next_req_id += 1;
                let req_id = guard.next_req_id;
                guard.active_workspace = Some(workspace_spec.clone());
                guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                    boot_epoch,
                    frame: encode_sync_fs_frame(req_id as u32),
                });
                guard
                    .outbound
                    .push_back(OutboundWorkerMsg::SwitchWorkspace {
                        boot_epoch,
                        req_id,
                        workspace_dir: workspace_spec.clone(),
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
    for frame in kill_frames {
        guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
            boot_epoch: current_epoch,
            frame,
        });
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

fn stash_failed_waiter<T>(
    waiter: ReplyWaiter<T>,
    err: anyhow::Error,
    deferred_wakers: &mut Vec<std::task::Waker>,
) {
    let mut slot = waiter.lock().unwrap_or_else(|e| e.into_inner());
    slot.0 = Some(Err(err));
    if let Some(waker) = slot.1.take() {
        deferred_wakers.push(waker);
    }
}

fn fail_guest_locked(guard: &mut SharedVmState, reason: impl Into<String>) {
    let reason = reason.into();
    web_sys::console::warn_1(&JsValue::from_str(&format!("[dl-wasm-linux] {reason}")));
    guard.ready_flag.store(false, Ordering::Release);
    guard.state = WasmGuestState::Unavailable(reason.clone());
    guard.probe = ProbePhase::Settled;
    guard.state_dirty = true;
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

fn handle_worker_message(runtime_id: u64, shared: &Arc<Mutex<SharedVmState>>, data: &JsValue) {
    let msg_type = js_sys::Reflect::get(data, &JsValue::from_str("type"))
        .ok()
        .and_then(|v| v.as_string())
        .unwrap_or_default();
    if msg_type == "home_dirs" || msg_type == "home_dir_created" {
        let req_id = js_sys::Reflect::get(data, &JsValue::from_str("reqId"))
            .ok()
            .and_then(|v| v.as_f64())
            .map(|n| n as u64)
            .unwrap_or(0);
        let ok = js_sys::Reflect::get(data, &JsValue::from_str("ok"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let err_msg = js_sys::Reflect::get(data, &JsValue::from_str("error"))
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| "Guest filesystem request failed".into());
        if msg_type == "home_dirs" {
            let waiter = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .home_list_waiters
                .remove(&req_id);
            if let Some(waiter) = waiter {
                let result = if ok {
                    let dirs = js_sys::Reflect::get(data, &JsValue::from_str("dirs"))
                        .ok()
                        .filter(|v| js_sys::Array::is_array(v))
                        .map(|v| {
                            js_sys::Array::from(&v)
                                .iter()
                                .filter_map(|item| item.as_string())
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    Ok(dirs)
                } else {
                    Err(anyhow::anyhow!(err_msg))
                };
                resolve_waiter(waiter, result);
            }
        } else {
            let waiter = shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .home_mkdir_waiters
                .remove(&req_id);
            if let Some(waiter) = waiter {
                let result = if ok {
                    Ok(())
                } else {
                    Err(anyhow::anyhow!(err_msg))
                };
                resolve_waiter(waiter, result);
            }
        }
        return;
    }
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
            "vm_loaded" => {
                if matches!(guard.probe, ProbePhase::AwaitingVmLoad { .. }) {
                    let snapshot_restored =
                        js_sys::Reflect::get(data, &JsValue::from_str("snapshotRestored"))
                            .ok()
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                    let probe_deadline = Instant::now() + STARTUP_PROBE_TIMEOUT;
                    let ping_nonce = random_u32_nonzero();
                    guard.state = WasmGuestState::Probing;
                    guard.state_dirty = true;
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
            "vm_boot_error" | "vm_fault" => {
                let detail = js_sys::Reflect::get(data, &JsValue::from_str("error"))
                    .ok()
                    .and_then(|v| v.as_string())
                    .unwrap_or_else(|| "WASM Linux VM Worker reported an error".into());
                fail_guest_locked(&mut guard, detail);
            }
            "workspace_switched" => {
                let req_id = js_sys::Reflect::get(data, &JsValue::from_str("reqId"))
                    .ok()
                    .and_then(|v| v.as_f64())
                    .map(|n| n as u64)
                    .unwrap_or(0);
                let ok = js_sys::Reflect::get(data, &JsValue::from_str("ok"))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if let ProbePhase::SwitchingProbeWorkspace {
                    deadline,
                    req_id: expected_req,
                    ref probe_nonce,
                } = guard.probe
                    && req_id == expected_req
                {
                    if !ok {
                        fail_guest_locked(
                            &mut guard,
                            "WASM Linux VM failed to mount /workspace in virtio-9p",
                        );
                    } else {
                        let nonce = probe_nonce.clone();
                        let script = format!(
                            "test \"$(/bin/busybox id -u 2>/dev/null || id -u)\" = 0 && \
                             test \"$(/bin/busybox id -g 2>/dev/null || id -g)\" = 0 && \
                             test \"$(/dl-bin/uname -m)\" = '{WASM_GUEST_ARCH}' && \
                             test -x /dl-bin/dl-bash && \
                             printf '%s' '{nonce}' > /workspace/.dl-probe && \
                             printf '%s' '{nonce}' > /root/.dl-probe-home && \
                             /dl-bin/cat /workspace/.dl-probe && \
                             rm -f /root/.dl-probe-home"
                        );
                        let mut argv = vec!["/dl-bin/bash".to_owned()];
                        argv.extend(CommandPath::command_args(script, true));
                        let env = vec![
                            ("PATH".to_owned(), DEFAULT_GUEST_PATH.to_owned()),
                            ("HOME".to_owned(), GUEST_HOME.to_owned()),
                            ("TMPDIR".to_owned(), "/tmp".to_owned()),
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
                                    probe_nonce: nonce,
                                    output_buf: Vec::new(),
                                    spawn_acked: false,
                                };
                                guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                                    boot_epoch: epoch,
                                    frame,
                                });
                            }
                            Err(err) => {
                                fail_guest_locked(&mut guard, err.to_string());
                            }
                        }
                    }
                }
            }
            "workspace_file" => {
                let req_id = js_sys::Reflect::get(data, &JsValue::from_str("reqId"))
                    .ok()
                    .and_then(|v| v.as_f64())
                    .map(|n| n as u64)
                    .unwrap_or(0);
                let ok = js_sys::Reflect::get(data, &JsValue::from_str("ok"))
                    .ok()
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if let ProbePhase::VerifyingOpfsRoundTrip {
                    req_id: expected_req,
                    ref probe_nonce,
                    mut witness,
                    ..
                } = guard.probe
                    && req_id == expected_req
                {
                    let bytes_match = ok
                        && js_sys::Reflect::get(data, &JsValue::from_str("data"))
                            .ok()
                            .filter(|v| !v.is_null() && !v.is_undefined())
                            .is_some_and(|buf| {
                                js_sys::Uint8Array::new(&buf).to_vec() == probe_nonce.as_bytes()
                            });
                    if bytes_match {
                        witness.workspace_mounted = true;
                        if witness.verified() {
                            guard.probe = ProbePhase::Settled;
                            guard.state = WasmGuestState::Ready(witness);
                            guard.ready_flag.store(true, Ordering::Release);
                            guard.state_dirty = true;
                        } else {
                            fail_guest_locked(
                                &mut guard,
                                "WASM Linux startup probe witness was incomplete",
                            );
                        }
                    } else {
                        fail_guest_locked(
                            &mut guard,
                            "WASM Linux /workspace marker did not persist across virtio-9p/OPFS",
                        );
                    }
                }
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
        if tag == TAG_READY && payload.len() >= 12 {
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
                    // Cold boot initial announcement: `dl-guestd` now owns `/dev/ttyS0` in raw
                    // mode, so send our explicit `TAG_PING` challenge and await its echo.
                    let epoch = guard.boot_epoch;
                    guard.outbound.push_back(OutboundWorkerMsg::GuestFrame {
                        boot_epoch: epoch,
                        frame: encode_ping_frame(ping_nonce),
                    });
                    return;
                }
                let Ok(probe_nonce) = random_hex_128() else {
                    fail_guest_locked(guard, "Probe randomness unavailable");
                    return;
                };
                guard.next_req_id += 1;
                let req_id = guard.next_req_id;
                let epoch = guard.boot_epoch;
                guard.active_workspace = Some(PROBE_WORKSPACE_NAME.to_owned());
                guard.probe = ProbePhase::SwitchingProbeWorkspace {
                    deadline,
                    req_id,
                    probe_nonce,
                };
                guard
                    .outbound
                    .push_back(OutboundWorkerMsg::SwitchWorkspace {
                        boot_epoch: epoch,
                        req_id,
                        workspace_dir: PROBE_WORKSPACE_NAME.to_owned(),
                    });
            }
        } else if tag == TAG_SYNC_ACK {
            // Guest VFS sync completed prior to workspace swap.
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
                        };
                        guard.next_req_id += 1;
                        let req_id = guard.next_req_id;
                        let epoch = guard.boot_epoch;
                        guard.probe = ProbePhase::VerifyingOpfsRoundTrip {
                            deadline: deadline_copy,
                            req_id,
                            probe_nonce: nonce_copy,
                            witness,
                        };
                        guard
                            .outbound
                            .push_back(OutboundWorkerMsg::ReadWorkspaceFile {
                                boot_epoch: epoch,
                                req_id,
                                workspace_dir: PROBE_WORKSPACE_NAME.to_owned(),
                                rel_path: ".dl-probe".to_owned(),
                            });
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

    let transport = if let Some(body) = web_sys::window()
        .and_then(|win| win.document())
        .and_then(|doc| doc.body())
    {
        let doc = web_sys::window()
            .and_then(|win| win.document())
            .context("Document unavailable for WASM Linux VM host iframe")?;
        let channel = web_sys::MessageChannel::new()
            .map_err(|err| anyhow::anyhow!("Could not create VM MessageChannel: {err:?}"))?;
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
        let on_load = Closure::<dyn FnMut(web_sys::Event)>::new(move |_event: web_sys::Event| {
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
        iframe.set_onload(Some(on_load.as_ref().unchecked_ref()));
        iframe.set_onerror(Some(on_error.as_ref().unchecked_ref()));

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
            _on_error: on_error,
        }
    } else {
        let opts = web_sys::WorkerOptions::new();
        opts.set_name("dl-vm-worker");
        opts.set_type(web_sys::WorkerType::Classic);
        let worker = web_sys::Worker::new_with_options(worker_url, &opts).map_err(|err| {
            let detail = err.as_string().unwrap_or_else(|| format!("{err:?}"));
            anyhow::anyhow!("Could not spawn WASM Linux VM Worker: {detail}")
        })?;
        worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        worker.set_onerror(Some(on_error.as_ref().unchecked_ref()));
        JsVmHostTransport::Worker {
            worker,
            _on_error: on_error,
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

fn flush_outbound(runtime_id: u64, shared: &Arc<Mutex<SharedVmState>>) {
    let messages: Vec<OutboundWorkerMsg> = {
        let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
        guard.outbound.drain(..).collect()
    };
    if messages.is_empty() {
        return;
    }

    JS_HOSTS.with(|map| {
        let mut hosts = map.borrow_mut();
        for item in messages {
            match item {
                OutboundWorkerMsg::Terminate => {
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
                    break;
                }
                OutboundWorkerMsg::Boot {
                    boot_epoch,
                    options,
                } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
                    let relay = select_wasm_network_relay(
                        options.network_enabled,
                        options.network_relay_url.as_deref(),
                        Some(DEFAULT_WASM_NETWORK_RELAY_URL),
                    );
                    let cfg = js_sys::Object::new();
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
                    set_opt_str(&cfg, "dlBashUrl", options.dl_bash_url.as_deref());
                    set_opt_str(&cfg, "networkRelayUrl", relay.as_deref());
                    set_u64(&cfg, "cpuCores", WASM_GUEST_CPU_CORES as u64);
                    set_u64(&cfg, "memoryMiB", WASM_GUEST_MEMORY_MIB as u64);
                    set_str(&cfg, "opfsRootDir", &options.opfs_root_dir);

                    let msg = js_sys::Object::new();
                    set_str(&msg, "op", "boot");
                    set_u64(&msg, "bootEpoch", boot_epoch);
                    let _ = js_sys::Reflect::set(&msg, &JsValue::from_str("config"), &cfg);
                    host_post_message(js, &msg);
                }
                OutboundWorkerMsg::SwitchWorkspace {
                    boot_epoch,
                    req_id,
                    workspace_dir,
                } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
                    let msg = js_sys::Object::new();
                    set_str(&msg, "op", "switch_workspace");
                    set_u64(&msg, "bootEpoch", boot_epoch);
                    set_u64(&msg, "reqId", req_id);
                    set_str(&msg, "workspaceDir", &workspace_dir);
                    host_post_message(js, &msg);
                }
                OutboundWorkerMsg::ReadWorkspaceFile {
                    boot_epoch,
                    req_id,
                    workspace_dir,
                    rel_path,
                } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
                    let msg = js_sys::Object::new();
                    set_str(&msg, "op", "read_workspace_file");
                    set_u64(&msg, "bootEpoch", boot_epoch);
                    set_u64(&msg, "reqId", req_id);
                    set_str(&msg, "workspaceDir", &workspace_dir);
                    set_str(&msg, "relPath", &rel_path);
                    host_post_message(js, &msg);
                }
                OutboundWorkerMsg::ListHomeDirs {
                    req_id,
                    rel_path,
                    opfs_root_dir,
                } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
                    let msg = js_sys::Object::new();
                    set_str(&msg, "op", "list_home_dirs");
                    set_u64(&msg, "reqId", req_id);
                    set_str(&msg, "relPath", &rel_path);
                    set_str(&msg, "opfsRootDir", &opfs_root_dir);
                    host_post_message(js, &msg);
                }
                OutboundWorkerMsg::CreateHomeDir {
                    req_id,
                    rel_path,
                    opfs_root_dir,
                } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
                    let msg = js_sys::Object::new();
                    set_str(&msg, "op", "create_home_dir");
                    set_u64(&msg, "reqId", req_id);
                    set_str(&msg, "relPath", &rel_path);
                    set_str(&msg, "opfsRootDir", &opfs_root_dir);
                    host_post_message(js, &msg);
                }
                OutboundWorkerMsg::GuestFrame { boot_epoch, frame } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
                    let msg = js_sys::Object::new();
                    set_str(&msg, "op", "guest_frame");
                    set_u64(&msg, "bootEpoch", boot_epoch);
                    let arr = js_sys::Uint8Array::from(frame.as_slice());
                    let _ = js_sys::Reflect::set(&msg, &JsValue::from_str("frame"), &arr);
                    host_post_message(js, &msg);
                }
                OutboundWorkerMsg::PortOpen {
                    boot_epoch,
                    token,
                    commands,
                } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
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
                OutboundWorkerMsg::PortResponse {
                    boot_epoch,
                    token,
                    line,
                } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
                    let msg = js_sys::Object::new();
                    set_str(&msg, "op", "port_response");
                    set_u64(&msg, "bootEpoch", boot_epoch);
                    set_str(&msg, "token", &token);
                    set_str(&msg, "line", &line);
                    host_post_message(js, &msg);
                }
                OutboundWorkerMsg::PortClose { boot_epoch, token } => {
                    let Some(js) = hosts.get(&runtime_id) else {
                        continue;
                    };
                    let msg = js_sys::Object::new();
                    set_str(&msg, "op", "port_close");
                    set_u64(&msg, "bootEpoch", boot_epoch);
                    set_str(&msg, "token", &token);
                    host_post_message(js, &msg);
                }
            }
        }
    });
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

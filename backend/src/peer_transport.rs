//! Cross-device E2EE peer and blind-relay transport (`PeerWire`, `PeerRpcRequest`,
//! `PeerRpcResponse`, `(DeviceId, epoch)`-fenced `RemoteCall<T>` / `SessionAction<T>`
//! / `ForkExecution`, 64 KiB encrypted chunking up to 16 MiB, Native `tungstenite`
//! worker + self-hosted zero-trust blind relay, and Web `web_sys::WebSocket` +
//! `wasm_bindgen_futures::spawn_local` worker).

#[cfg(not(target_family = "wasm"))]
use crate::device_federation::RelayChallenge;
use crate::device_federation::{
    AeadEnvelope, DeviceId, DeviceIdentity, E2eeSessionCipher, ExportedTranscript, PairedDevice,
    PairingAccept, PairingInitiatorState, PairingInvite, PairingRequest, RelayAuth, RelayConfig,
    RelayControlFrame, RelayHello, RemoteAttachmentSource, RemoteCommandDecision, RemoteEditMode,
    RemoteForkPoint, RemoteSessionDetail, RemoteSessionSummary, RemoteTerminalMode, SessionAuth,
    SessionHandshakeInitiator, SessionHandshakeResponder, SessionInit, SessionReady, SessionRef,
    SessionResp, now_ms, random_bytes, respond_to_pairing_request, valid_device_id,
};
use crate::{Actor, Body, Project, Request, SessionBinding, TerminalOutputPage};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

#[cfg(not(target_family = "wasm"))]
use std::{
    io::ErrorKind,
    net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{Condvar, mpsc},
    thread,
    time::{Duration, Instant},
};
#[cfg(not(target_family = "wasm"))]
use tungstenite::{Message as WsMessage, WebSocket, stream::MaybeTlsStream};

#[cfg(target_family = "wasm")]
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
#[cfg(target_family = "wasm")]
use web_time::{Duration, Instant};

/// Maximum plaintext bytes carried inside a single AEAD-encrypted chunk (64 KiB).
pub const MAX_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum serialized `PeerWire` message size across chunks (16 MiB).
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum concurrent partial multi-chunk assemblies buffered per peer session.
pub const MAX_CONCURRENT_ASSEMBLIES: usize = 8;

/// Maximum raw forwarded payload accepted by the blind relay per frame.
pub const MAX_RELAY_FRAME_BYTES: usize = MAX_CHUNK_BYTES + 4096;

/// Keepalive encrypted ping interval on established E2EE sessions (10 seconds).
pub const PING_INTERVAL: Duration = Duration::from_secs(10);

/// Peer liveness deadline before fencing the epoch and disconnecting (25 seconds).
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(25);

/// Maximum time allowed for a 2-RTT session or pairing handshake (15 seconds).
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Exponential reconnect backoff ladder in milliseconds while foregrounded.
pub const RECONNECT_BACKOFF_MS: [u64; 6] = [1_000, 2_000, 4_000, 8_000, 16_000, 30_000];

// ============================================================================
// Wire Protocol Messages (`PeerRpcRequest`, `PeerRpcResponse`, `PeerWire`)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PeerRpcRequest {
    SubscribeSession {
        core: Actor,
    },
    UnsubscribeSession {
        core: Actor,
    },
    SubmitPrompt {
        core: Actor,
        body: Body,
    },
    FollowPrompt {
        request: Request,
        body: Body,
    },
    AttachText {
        text: String,
    },
    EditMessage {
        core: Actor,
        key: u64,
        ordinal: usize,
        text: String,
        mode: RemoteEditMode,
    },
    StopSession {
        core: Actor,
    },
    CancelRequest {
        request: Request,
    },
    ReviewCommand {
        core: Actor,
        review_id: u64,
        decision: RemoteCommandDecision,
    },
    SetTerminalMode {
        core: Actor,
        mode: RemoteTerminalMode,
    },
    RenameSession {
        core: Actor,
        title: String,
    },
    MoveSession {
        core: Actor,
        binding: SessionBinding,
    },
    ArchiveSession {
        core: Actor,
    },
    RestoreSession {
        core: Actor,
    },
    ReadAttachment {
        core: Actor,
        source: RemoteAttachmentSource,
        attachment_id: u64,
    },
    ReadTerminalOutput {
        core: Actor,
        output_id: String,
        cursor: u64,
    },
    ExportFork {
        source: Actor,
        point: RemoteForkPoint,
    },
    ImportFork {
        binding: SessionBinding,
        transcript: ExportedTranscript,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeerRpcResponse {
    Ack,
    Subscribed {
        core: Actor,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<Box<RemoteSessionDetail>>,
    },
    Submitted {
        key: u64,
    },
    AttachedText {
        id: u64,
    },
    EditedMessage {
        request: Request,
    },
    CommandReviewed {
        applied: bool,
    },
    AttachmentContent {
        text: String,
    },
    TerminalOutputPage {
        #[serde(with = "crate::device_federation::serde_terminal_page")]
        page: TerminalOutputPage,
    },
    ForkExported {
        transcript: ExportedTranscript,
    },
    ForkImported {
        core: Actor,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum PeerWire {
    DirectoryPush {
        seq: u64,
        projects: Vec<Project>,
        summaries: Vec<RemoteSessionSummary>,
    },
    SessionDetailPush {
        seq: u64,
        detail: Box<RemoteSessionDetail>,
    },
    RpcRequest {
        call_id: u64,
        request: PeerRpcRequest,
    },
    RpcResponse {
        call_id: u64,
        result: std::result::Result<PeerRpcResponse, String>,
    },
    Ping {
        sent_at_ms: u64,
        nonce: u64,
    },
    Pong {
        echo_sent_at_ms: u64,
        nonce: u64,
    },
}

/// Outer peer-to-peer packet exchanged either directly over a peer WebSocket
/// or inside `RelayControlFrame::Forward::payload`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "pkt", rename_all = "snake_case")]
pub enum PeerHandshakePacket {
    PairingRequest(PairingRequest),
    PairingAccept(PairingAccept),
    PairingRejected {
        #[serde(with = "crate::device_federation::serde_b64_32")]
        psk_id: [u8; 32],
        message: String,
    },
    SessionInit(SessionInit),
    SessionResp(SessionResp),
    SessionAuth(SessionAuth),
    SessionReady(SessionReady),
    SessionClose {
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerTransportPacket {
    Handshake(PeerHandshakePacket),
    Encrypted(AeadEnvelope),
}

const PKT_TAG_HANDSHAKE: u8 = 0x01;
const PKT_TAG_ENCRYPTED: u8 = 0x02;
const RELAY_TAG_JSON: u8 = 0x10;
const RELAY_TAG_FORWARD_BIN: u8 = 0x11;

impl PeerTransportPacket {
    pub fn to_wire_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::Handshake(hs) => {
                let json = serde_json::to_vec(hs)?;
                let mut out = Vec::with_capacity(1 + json.len());
                out.push(PKT_TAG_HANDSHAKE);
                out.extend_from_slice(&json);
                Ok(out)
            }
            Self::Encrypted(env) => {
                let raw = env.to_wire_bytes();
                let mut out = Vec::with_capacity(1 + raw.len());
                out.push(PKT_TAG_ENCRYPTED);
                out.extend_from_slice(&raw);
                Ok(out)
            }
        }
    }

    pub fn from_wire_bytes(bytes: &[u8]) -> Result<Self> {
        let (&tag, rest) = bytes.split_first().context("Empty peer transport packet")?;
        match tag {
            PKT_TAG_HANDSHAKE => Ok(Self::Handshake(serde_json::from_slice(rest)?)),
            PKT_TAG_ENCRYPTED => Ok(Self::Encrypted(AeadEnvelope::from_wire_bytes(rest)?)),
            _ => bail!("Unknown peer transport packet tag: 0x{tag:02x}"),
        }
    }
}

pub fn encode_relay_frame(frame: &RelayControlFrame) -> Result<Vec<u8>> {
    if let RelayControlFrame::Forward {
        from,
        to,
        channel_id,
        payload,
    } = frame
        && from.0.len() == 64
        && to.0.len() == 64
    {
        let mut out = Vec::with_capacity(1 + 64 + 64 + 16 + 4 + payload.len());
        out.push(RELAY_TAG_FORWARD_BIN);
        out.extend_from_slice(from.0.as_bytes());
        out.extend_from_slice(to.0.as_bytes());
        out.extend_from_slice(channel_id);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        return Ok(out);
    }
    let json = serde_json::to_vec(frame)?;
    let mut out = Vec::with_capacity(1 + json.len());
    out.push(RELAY_TAG_JSON);
    out.extend_from_slice(&json);
    Ok(out)
}

pub fn decode_relay_frame(bytes: &[u8]) -> Result<RelayControlFrame> {
    let (&tag, rest) = bytes.split_first().context("Empty relay frame")?;
    match tag {
        RELAY_TAG_FORWARD_BIN => {
            ensure!(rest.len() >= 148, "Truncated binary relay forward header");
            let from_str = std::str::from_utf8(&rest[0..64])
                .context("Invalid UTF-8 in binary relay `from` DeviceId")?;
            let to_str = std::str::from_utf8(&rest[64..128])
                .context("Invalid UTF-8 in binary relay `to` DeviceId")?;
            let mut channel_id = [0u8; 16];
            channel_id.copy_from_slice(&rest[128..144]);
            let len = u32::from_be_bytes(rest[144..148].try_into().unwrap()) as usize;
            ensure!(
                len <= MAX_RELAY_FRAME_BYTES,
                "Relay forward frame exceeds maximum size ({len} bytes)"
            );
            ensure!(
                rest.len() == 148 + len,
                "Relay forward frame length mismatch"
            );
            let from = DeviceId(from_str.to_owned());
            let to = DeviceId(to_str.to_owned());
            ensure!(
                valid_device_id(&from) && valid_device_id(&to),
                "Relay forward frame carries invalid DeviceId"
            );
            Ok(RelayControlFrame::Forward {
                from,
                to,
                channel_id,
                payload: rest[148..].to_vec(),
            })
        }
        RELAY_TAG_JSON => Ok(serde_json::from_slice(rest)?),
        b'{' => Ok(serde_json::from_slice(bytes)?),
        _ => bail!("Unknown relay frame tag: 0x{tag:02x}"),
    }
}

// ============================================================================
// 64 KiB Encrypted Chunking (up to 16 MiB)
// ============================================================================

const CHUNK_MAGIC: [u8; 4] = *b"DLC1";
const CHUNK_HEADER_BYTES: usize = 28;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncryptedChunk {
    pub message_id: u64,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub total_bytes: u32,
    pub data: Vec<u8>,
}

impl EncryptedChunk {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(CHUNK_HEADER_BYTES + self.data.len());
        out.extend_from_slice(&CHUNK_MAGIC);
        out.extend_from_slice(&self.message_id.to_be_bytes());
        out.extend_from_slice(&self.chunk_index.to_be_bytes());
        out.extend_from_slice(&self.total_chunks.to_be_bytes());
        out.extend_from_slice(&self.total_bytes.to_be_bytes());
        out.extend_from_slice(&(self.data.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() >= CHUNK_HEADER_BYTES,
            "Truncated encrypted chunk header"
        );
        ensure!(bytes[0..4] == CHUNK_MAGIC, "Invalid encrypted chunk magic");
        let message_id = u64::from_be_bytes(bytes[4..12].try_into().unwrap());
        let chunk_index = u32::from_be_bytes(bytes[12..16].try_into().unwrap());
        let total_chunks = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let total_bytes = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        let data_len = u32::from_be_bytes(bytes[24..28].try_into().unwrap()) as usize;
        ensure!(
            data_len <= MAX_CHUNK_BYTES,
            "Encrypted chunk exceeds 64 KiB ceiling ({data_len} bytes)"
        );
        ensure!(
            bytes.len() == CHUNK_HEADER_BYTES + data_len,
            "Encrypted chunk byte length mismatch"
        );
        Ok(Self {
            message_id,
            chunk_index,
            total_chunks,
            total_bytes,
            data: bytes[CHUNK_HEADER_BYTES..].to_vec(),
        })
    }
}

/// Serializes `wire` and encrypts it as one or more 64 KiB ChaCha20-Poly1305
/// AEAD envelopes (up to 16 MiB total message size).
pub fn split_into_encrypted_chunks(
    cipher: &mut E2eeSessionCipher,
    message_id: u64,
    wire: &PeerWire,
) -> Result<Vec<AeadEnvelope>> {
    let raw = serde_json::to_vec(wire)?;
    ensure!(
        raw.len() <= MAX_MESSAGE_BYTES,
        "Serialized PeerWire message ({} bytes) exceeds 16 MiB limit",
        raw.len()
    );
    let total_bytes = raw.len() as u32;
    let slices: Vec<&[u8]> = if raw.is_empty() {
        vec![&[]]
    } else {
        raw.chunks(MAX_CHUNK_BYTES).collect()
    };
    let total_chunks = slices.len() as u32;
    let mut envelopes = Vec::with_capacity(slices.len());
    for (idx, slice) in slices.into_iter().enumerate() {
        let chunk = EncryptedChunk {
            message_id,
            chunk_index: idx as u32,
            total_chunks,
            total_bytes,
            data: slice.to_vec(),
        };
        envelopes.push(cipher.seal(&chunk.to_bytes())?);
    }
    Ok(envelopes)
}

struct PartialAssembly {
    next_index: u32,
    total_chunks: u32,
    total_bytes: usize,
    buffer: Vec<u8>,
}

/// Bounded streaming reassembler for 64 KiB AEAD-authenticated chunks up to 16 MiB.
#[derive(Default)]
pub struct ChunkAssembler {
    in_flight: BTreeMap<u64, PartialAssembly>,
}

impl ChunkAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.in_flight.clear();
    }

    pub fn accept_envelope(
        &mut self,
        cipher: &mut E2eeSessionCipher,
        envelope: &AeadEnvelope,
    ) -> Result<Option<PeerWire>> {
        let plaintext = cipher.open(envelope)?;
        let chunk = EncryptedChunk::from_bytes(&plaintext)?;
        self.accept_chunk(chunk)
    }

    pub fn accept_chunk(&mut self, chunk: EncryptedChunk) -> Result<Option<PeerWire>> {
        ensure!(chunk.total_chunks >= 1, "Chunk total_chunks must be >= 1");
        let total_bytes = chunk.total_bytes as usize;
        ensure!(
            total_bytes <= MAX_MESSAGE_BYTES,
            "Chunked message declares {} bytes (exceeds 16 MiB ceiling)",
            total_bytes
        );
        let expected_chunks = if total_bytes == 0 {
            1
        } else {
            total_bytes.div_ceil(MAX_CHUNK_BYTES)
        };
        ensure!(
            chunk.total_chunks as usize == expected_chunks,
            "Chunk total_chunks {} inconsistent with total_bytes {}",
            chunk.total_chunks,
            total_bytes
        );
        ensure!(
            chunk.chunk_index < chunk.total_chunks,
            "Chunk index out of bounds"
        );
        let is_last = chunk.chunk_index + 1 == chunk.total_chunks;
        if !is_last {
            ensure!(
                chunk.data.len() == MAX_CHUNK_BYTES,
                "Non-terminal chunk must be exactly 64 KiB"
            );
        } else {
            let expected_last_len = total_bytes - (chunk.chunk_index as usize) * MAX_CHUNK_BYTES;
            ensure!(
                chunk.data.len() == expected_last_len,
                "Terminal chunk byte count mismatch"
            );
        }

        // Fast path for single-chunk messages (`total_chunks == 1`).
        if chunk.total_chunks == 1 {
            ensure!(
                !self.in_flight.contains_key(&chunk.message_id),
                "Duplicate message_id for single-chunk message"
            );
            let msg: PeerWire = serde_json::from_slice(&chunk.data)?;
            return Ok(Some(msg));
        }

        if chunk.chunk_index == 0 {
            ensure!(
                !self.in_flight.contains_key(&chunk.message_id),
                "Duplicate initial chunk for message_id {}",
                chunk.message_id
            );
            ensure!(
                self.in_flight.len() < MAX_CONCURRENT_ASSEMBLIES,
                "Too many concurrent multi-chunk assemblies in flight"
            );
            let mut buffer = Vec::with_capacity(total_bytes);
            buffer.extend_from_slice(&chunk.data);
            self.in_flight.insert(
                chunk.message_id,
                PartialAssembly {
                    next_index: 1,
                    total_chunks: chunk.total_chunks,
                    total_bytes,
                    buffer,
                },
            );
            return Ok(None);
        }

        let mut entry = self
            .in_flight
            .remove(&chunk.message_id)
            .with_context(|| format!("Missing prior chunks for message_id {}", chunk.message_id))?;
        if chunk.chunk_index != entry.next_index
            || chunk.total_chunks != entry.total_chunks
            || total_bytes != entry.total_bytes
        {
            bail!(
                "Out-of-order or mismatched chunk {} for message_id {}",
                chunk.chunk_index,
                chunk.message_id
            );
        }
        entry.buffer.extend_from_slice(&chunk.data);
        entry.next_index += 1;

        if is_last {
            ensure!(
                entry.buffer.len() == entry.total_bytes,
                "Assembled payload size mismatch"
            );
            let msg: PeerWire = serde_json::from_slice(&entry.buffer)?;
            Ok(Some(msg))
        } else {
            self.in_flight.insert(chunk.message_id, entry);
            Ok(None)
        }
    }
}

// ============================================================================
// Non-Blocking `(DeviceId, epoch)`-Fenced `RemoteCall<T>`, `SessionAction<T>`,
// and `ForkExecution`
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteCallState<T> {
    Pending,
    Ready(T),
    Failed(String),
}

type CallCallback<T> = Box<dyn FnOnce(std::result::Result<T, String>) + Send>;

struct RemoteCallSlot<T> {
    outcome: Option<std::result::Result<T, String>>,
    callbacks: Vec<CallCallback<T>>,
}

impl<T> Default for RemoteCallSlot<T> {
    fn default() -> Self {
        Self {
            outcome: None,
            callbacks: Vec::new(),
        }
    }
}

pub(crate) struct RemoteCallResolver<T> {
    slot: Arc<Mutex<RemoteCallSlot<T>>>,
}

impl<T> RemoteCallResolver<T> {
    pub(crate) fn resolve(self, result: std::result::Result<T, String>)
    where
        T: Clone,
    {
        let callbacks = {
            let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            if guard.outcome.is_some() {
                return;
            }
            guard.outcome = Some(result.clone());
            std::mem::take(&mut guard.callbacks)
        };
        for cb in callbacks {
            cb(result.clone());
        }
    }
}

/// Non-blocking handle for an in-flight RPC to a remote device, fenced strictly
/// by `(DeviceId, epoch)` so disconnects fail pending calls immediately.
pub struct RemoteCall<T> {
    call_id: u64,
    peer: DeviceId,
    epoch: u64,
    slot: Arc<Mutex<RemoteCallSlot<T>>>,
}

impl<T> Clone for RemoteCall<T> {
    fn clone(&self) -> Self {
        Self {
            call_id: self.call_id,
            peer: self.peer.clone(),
            epoch: self.epoch,
            slot: Arc::clone(&self.slot),
        }
    }
}

impl<T> fmt::Debug for RemoteCall<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state_label = {
            let guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            match &guard.outcome {
                None => "pending",
                Some(Ok(_)) => "ready",
                Some(Err(_)) => "failed",
            }
        };
        f.debug_struct("RemoteCall")
            .field("call_id", &self.call_id)
            .field("peer", &self.peer)
            .field("epoch", &self.epoch)
            .field("state", &state_label)
            .finish()
    }
}

impl<T> RemoteCall<T> {
    pub(crate) fn pending(
        peer: DeviceId,
        epoch: u64,
        call_id: u64,
    ) -> (Self, RemoteCallResolver<T>) {
        let slot = Arc::new(Mutex::new(RemoteCallSlot::default()));
        (
            Self {
                call_id,
                peer,
                epoch,
                slot: Arc::clone(&slot),
            },
            RemoteCallResolver { slot },
        )
    }

    pub fn ready(peer: DeviceId, epoch: u64, call_id: u64, value: T) -> Self {
        let slot = Arc::new(Mutex::new(RemoteCallSlot {
            outcome: Some(Ok(value)),
            callbacks: Vec::new(),
        }));
        Self {
            call_id,
            peer,
            epoch,
            slot,
        }
    }

    pub fn failed(peer: DeviceId, epoch: u64, call_id: u64, error: impl Into<String>) -> Self {
        let slot = Arc::new(Mutex::new(RemoteCallSlot {
            outcome: Some(Err(error.into())),
            callbacks: Vec::new(),
        }));
        Self {
            call_id,
            peer,
            epoch,
            slot,
        }
    }

    pub fn call_id(&self) -> u64 {
        self.call_id
    }

    pub fn peer(&self) -> &DeviceId {
        &self.peer
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn fence(&self) -> (&DeviceId, u64) {
        (&self.peer, self.epoch)
    }

    pub fn is_pending(&self) -> bool {
        let guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        guard.outcome.is_none()
    }

    pub fn is_finished(&self) -> bool {
        !self.is_pending()
    }

    /// Non-blocking peek of the call's current state.
    pub fn poll(&self) -> RemoteCallState<T>
    where
        T: Clone,
    {
        let guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        match &guard.outcome {
            None => RemoteCallState::Pending,
            Some(Ok(value)) => RemoteCallState::Ready(value.clone()),
            Some(Err(err)) => RemoteCallState::Failed(err.clone()),
        }
    }

    /// Consumes the terminal result once settled; returns `None` while pending.
    pub fn try_take(&self) -> Option<std::result::Result<T, String>> {
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        guard.outcome.take()
    }

    /// Chains a non-blocking projection onto this `RemoteCall`, preserving the
    /// exact `(DeviceId, epoch)` fence and immediate disconnect failure behavior.
    pub fn map<U, F>(&self, mapper: F) -> RemoteCall<U>
    where
        T: Clone + Send + 'static,
        U: Clone + Send + 'static,
        F: FnOnce(T) -> std::result::Result<U, String> + Send + 'static,
    {
        let (derived, resolver) = RemoteCall::pending(self.peer.clone(), self.epoch, self.call_id);
        let immediate = {
            let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.outcome.clone() {
                Some((existing, mapper))
            } else {
                guard.callbacks.push(Box::new(move |res| match res {
                    Ok(val) => resolver.resolve(mapper(val)),
                    Err(err) => resolver.resolve(Err(err)),
                }));
                None
            }
        };
        if let Some((existing, mapper)) = immediate {
            let mapped = existing.and_then(mapper);
            let mut guard = derived.slot.lock().unwrap_or_else(|e| e.into_inner());
            guard.outcome = Some(mapped);
        }
        derived
    }
}

/// Result of dispatching a command targeting a `SessionRef`: local sessions
/// execute synchronously in `Immediate(T)`, while remote sessions return a
/// non-blocking `(DeviceId, epoch)`-fenced `Remote(RemoteCall<T>)`.
#[derive(Debug)]
pub enum SessionAction<T> {
    Immediate(T),
    Remote(RemoteCall<T>),
}

impl<T> SessionAction<T> {
    pub fn is_immediate(&self) -> bool {
        matches!(self, Self::Immediate(_))
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }
}

/// Result of executing a local or cross-device `Fork` onto a target `DeviceId`.
#[derive(Debug)]
pub enum ForkExecution {
    Immediate(SessionRef),
    Remote(RemoteCall<SessionRef>),
}

impl ForkExecution {
    pub fn into_action(self) -> SessionAction<SessionRef> {
        match self {
            Self::Immediate(r) => SessionAction::Immediate(r),
            Self::Remote(c) => SessionAction::Remote(c),
        }
    }
}

// ============================================================================
// Inbound Events Consumed by `Backend::pump()`
// ============================================================================

#[derive(Clone, Debug)]
pub enum PeerInbound {
    DevicePaired {
        peer: PairedDevice,
    },
    PeerConnecting {
        peer: DeviceId,
    },
    PeerConnected {
        peer: DeviceId,
        epoch: u64,
    },
    PeerDisconnected {
        peer: DeviceId,
        epoch: u64,
        reason: String,
    },
    DirectoryPush {
        peer: DeviceId,
        epoch: u64,
        seq: u64,
        projects: Vec<Project>,
        summaries: Vec<RemoteSessionSummary>,
    },
    SessionDetailPush {
        peer: DeviceId,
        epoch: u64,
        seq: u64,
        detail: Box<RemoteSessionDetail>,
    },
    RpcRequest {
        peer: DeviceId,
        epoch: u64,
        call_id: u64,
        request: PeerRpcRequest,
    },
}

// ============================================================================
// Cross-Platform Protocol Engine (Shared by Native `tungstenite` & Web `web_sys`)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SocketId {
    Relay,
    Direct(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeerRoute {
    Relay { channel_id: [u8; 16] },
    Direct { conn_id: u64 },
}

#[derive(Clone, Debug)]
pub(crate) enum DriverAction {
    OpenRelay {
        url: String,
    },
    CloseRelay,
    OpenDirect {
        conn_id: u64,
        url: String,
        target_peer: DeviceId,
    },
    CloseDirect {
        conn_id: u64,
    },
    SendRaw {
        socket: SocketId,
        bytes: Vec<u8>,
    },
}

enum RelayLinkState {
    Disconnected,
    Opening {
        url: String,
        started_at: Instant,
    },
    AwaitingChallenge {
        url: String,
        hello: RelayHello,
        started_at: Instant,
    },
    AwaitingAuthOk {
        url: String,
        started_at: Instant,
    },
    Authenticated {
        url: String,
        last_rx_at: Instant,
    },
}

enum HandshakeSlot {
    Initiating {
        route: PeerRoute,
        started_at: Instant,
        state: SessionHandshakeInitiator,
    },
    Responding {
        route: PeerRoute,
        started_at: Instant,
        state: SessionHandshakeResponder,
    },
}

struct ActivePeerSession {
    epoch: u64,
    route: PeerRoute,
    cipher: E2eeSessionCipher,
    assembler: ChunkAssembler,
    next_message_id: u64,
    last_inbound_at: Instant,
    last_ping_at: Instant,
    ping_nonce: u64,
    next_push_seq: u64,
}

#[derive(Default)]
struct PeerSlot {
    backoff_step: usize,
    next_retry_at: Option<Instant>,
    direct_conn_opening: Option<(u64, Instant)>,
    direct_conn_open: Option<u64>,
    handshake: Option<HandshakeSlot>,
    active: Option<ActivePeerSession>,
}

struct PendingRpcEntry {
    peer: DeviceId,
    epoch: u64,
    resolver: RemoteCallResolver<PeerRpcResponse>,
}

struct PendingPairingJoin {
    inviter_id: DeviceId,
    channel_id: [u8; 16],
    direct_conn_id: Option<u64>,
    use_relay_url: Option<String>,
    sent: bool,
    started_at: Instant,
    initiator: Option<PairingInitiatorState>,
    request: PairingRequest,
    resolver: RemoteCallResolver<PairedDevice>,
}

pub(crate) struct SharedTransportState {
    identity: DeviceIdentity,
    relay_config: RelayConfig,
    foreground: bool,
    shutdown: bool,
    next_epoch: u64,
    next_call_id: u64,
    next_conn_id: u64,
    relay_state: RelayLinkState,
    relay_backoff_step: usize,
    relay_next_retry_at: Option<Instant>,
    paired: BTreeMap<DeviceId, PairedDevice>,
    peers: BTreeMap<DeviceId, PeerSlot>,
    direct_conn_peers: BTreeMap<u64, Option<DeviceId>>,
    pending_rpcs: BTreeMap<u64, PendingRpcEntry>,
    active_invites: BTreeMap<[u8; 32], PairingInvite>,
    pending_joins: Vec<PendingPairingJoin>,
    cached_local_directory: Option<(Vec<Project>, Vec<RemoteSessionSummary>)>,
    inbound: VecDeque<PeerInbound>,
    actions: VecDeque<DriverAction>,
}

impl SharedTransportState {
    fn new(
        identity: DeviceIdentity,
        relay_config: RelayConfig,
        paired_devices: Vec<PairedDevice>,
        foreground: bool,
    ) -> Self {
        let mut paired = BTreeMap::new();
        let mut peers = BTreeMap::new();
        for p in paired_devices {
            if p.device_id != identity.device_id && p.is_valid() {
                peers.insert(p.device_id.clone(), PeerSlot::default());
                paired.insert(p.device_id.clone(), p);
            }
        }
        Self {
            identity,
            relay_config,
            foreground,
            shutdown: false,
            next_epoch: 1,
            next_call_id: 1,
            next_conn_id: 1,
            relay_state: RelayLinkState::Disconnected,
            relay_backoff_step: 0,
            relay_next_retry_at: None,
            paired,
            peers,
            direct_conn_peers: BTreeMap::new(),
            pending_rpcs: BTreeMap::new(),
            active_invites: BTreeMap::new(),
            pending_joins: Vec::new(),
            cached_local_directory: None,
            inbound: VecDeque::new(),
            actions: VecDeque::new(),
        }
    }

    fn alloc_call_id(&mut self) -> u64 {
        let id = self.next_call_id;
        self.next_call_id = self.next_call_id.saturating_add(1);
        id
    }

    fn alloc_epoch(&mut self) -> u64 {
        let ep = self.next_epoch;
        self.next_epoch = self.next_epoch.saturating_add(1);
        ep
    }

    fn alloc_conn_id(&mut self) -> u64 {
        let id = self.next_conn_id;
        self.next_conn_id = self.next_conn_id.saturating_add(1);
        id
    }

    fn fail_pending_rpcs(
        &mut self,
        peer: &DeviceId,
        epoch: Option<u64>,
        reason: &str,
    ) -> Vec<(RemoteCallResolver<PeerRpcResponse>, String)> {
        let matching_ids: Vec<u64> = self
            .pending_rpcs
            .iter()
            .filter(|(_, entry)| {
                &entry.peer == peer && epoch.is_none_or(|expected| entry.epoch == expected)
            })
            .map(|(&id, _)| id)
            .collect();
        let mut to_fail = Vec::with_capacity(matching_ids.len());
        for id in matching_ids {
            if let Some(entry) = self.pending_rpcs.remove(&id) {
                to_fail.push((entry.resolver, reason.to_owned()));
            }
        }
        to_fail
    }

    fn fail_all_pending_rpcs(
        &mut self,
        reason: &str,
    ) -> Vec<(RemoteCallResolver<PeerRpcResponse>, String)> {
        let drained = std::mem::take(&mut self.pending_rpcs);
        drained
            .into_values()
            .map(|entry| (entry.resolver, reason.to_owned()))
            .collect()
    }

    fn desired_relay_url(&self) -> Option<String> {
        if !self.foreground || self.shutdown {
            return None;
        }
        if self.relay_config.enabled
            && let Some(url) = &self.relay_config.relay_url
        {
            return Some(url.clone());
        }
        for invite in self.active_invites.values() {
            if let Some(url) = &invite.relay_url {
                return Some(url.clone());
            }
        }
        for join in &self.pending_joins {
            if let Some(url) = &join.use_relay_url {
                return Some(url.clone());
            }
        }
        None
    }

    fn send_packet_over_route(
        &mut self,
        peer_id: &DeviceId,
        route: PeerRoute,
        packet: &PeerTransportPacket,
    ) -> Result<()> {
        let payload = packet.to_wire_bytes()?;
        match route {
            PeerRoute::Direct { conn_id } => {
                self.actions.push_back(DriverAction::SendRaw {
                    socket: SocketId::Direct(conn_id),
                    bytes: payload,
                });
                Ok(())
            }
            PeerRoute::Relay { channel_id } => {
                ensure!(
                    matches!(self.relay_state, RelayLinkState::Authenticated { .. }),
                    "Relay link is not authenticated"
                );
                let frame = RelayControlFrame::Forward {
                    from: self.identity.device_id.clone(),
                    to: peer_id.clone(),
                    channel_id,
                    payload,
                };
                let bytes = encode_relay_frame(&frame)?;
                self.actions.push_back(DriverAction::SendRaw {
                    socket: SocketId::Relay,
                    bytes,
                });
                Ok(())
            }
        }
    }

    fn send_encrypted_wire(&mut self, peer_id: &DeviceId, wire: &PeerWire) -> Result<()> {
        let slot = self
            .peers
            .get_mut(peer_id)
            .context("Unknown paired device")?;
        let active = slot
            .active
            .as_mut()
            .context("Peer does not have an active E2EE session")?;
        let msg_id = active.next_message_id;
        active.next_message_id = active.next_message_id.saturating_add(1);
        let route = active.route;
        let envelopes = split_into_encrypted_chunks(&mut active.cipher, msg_id, wire)?;
        for env in envelopes {
            let pkt = PeerTransportPacket::Encrypted(env);
            self.send_packet_over_route(peer_id, route, &pkt)?;
        }
        Ok(())
    }

    fn teardown_peer_session(
        &mut self,
        peer_id: &DeviceId,
        reason: &str,
        now: Instant,
        schedule_retry: bool,
    ) -> Vec<(RemoteCallResolver<PeerRpcResponse>, String)> {
        let mut dropped_epoch = None;
        let mut close_conn = None;
        if let Some(slot) = self.peers.get_mut(peer_id) {
            slot.handshake = None;
            if let Some(active) = slot.active.take() {
                dropped_epoch = Some(active.epoch);
                if let PeerRoute::Direct { conn_id } = active.route {
                    close_conn = Some(conn_id);
                }
            }
            if schedule_retry {
                let delay_ms =
                    RECONNECT_BACKOFF_MS[slot.backoff_step.min(RECONNECT_BACKOFF_MS.len() - 1)];
                slot.backoff_step = (slot.backoff_step + 1).min(RECONNECT_BACKOFF_MS.len() - 1);
                slot.next_retry_at = Some(now + Duration::from_millis(delay_ms));
            }
        }
        if let Some(conn_id) = close_conn {
            self.direct_conn_peers.remove(&conn_id);
            if let Some(slot) = self.peers.get_mut(peer_id)
                && slot.direct_conn_open == Some(conn_id)
            {
                slot.direct_conn_open = None;
            }
            self.actions
                .push_back(DriverAction::CloseDirect { conn_id });
        }
        if let Some(epoch) = dropped_epoch {
            self.inbound.push_back(PeerInbound::PeerDisconnected {
                peer: peer_id.clone(),
                epoch,
                reason: reason.to_owned(),
            });
            self.fail_pending_rpcs(peer_id, Some(epoch), reason)
        } else {
            Vec::new()
        }
    }

    fn teardown_all(
        &mut self,
        reason: &str,
        now: Instant,
    ) -> (
        Vec<(RemoteCallResolver<PeerRpcResponse>, String)>,
        Vec<(RemoteCallResolver<PairedDevice>, String)>,
    ) {
        let peer_ids: Vec<DeviceId> = self.peers.keys().cloned().collect();
        let mut failed_rpcs = Vec::new();
        for pid in peer_ids {
            failed_rpcs.extend(self.teardown_peer_session(&pid, reason, now, false));
            if let Some(slot) = self.peers.get_mut(&pid) {
                slot.direct_conn_opening = None;
                slot.direct_conn_open = None;
            }
        }
        failed_rpcs.extend(self.fail_all_pending_rpcs(reason));

        let open_conns: Vec<u64> = self.direct_conn_peers.keys().copied().collect();
        self.direct_conn_peers.clear();
        for conn_id in open_conns {
            self.actions
                .push_back(DriverAction::CloseDirect { conn_id });
        }
        if !matches!(self.relay_state, RelayLinkState::Disconnected) {
            self.relay_state = RelayLinkState::Disconnected;
            self.actions.push_back(DriverAction::CloseRelay);
        }

        let joins = std::mem::take(&mut self.pending_joins);
        let failed_joins = joins
            .into_iter()
            .map(|j| (j.resolver, reason.to_owned()))
            .collect();
        (failed_rpcs, failed_joins)
    }

    fn establish_peer_session(
        &mut self,
        peer_id: &DeviceId,
        route: PeerRoute,
        cipher: E2eeSessionCipher,
        now: Instant,
    ) -> Vec<(RemoteCallResolver<PeerRpcResponse>, String)> {
        let prior_failures =
            self.teardown_peer_session(peer_id, "Replaced by newer peer session epoch", now, false);
        let epoch = self.alloc_epoch();
        let slot = self.peers.entry(peer_id.clone()).or_default();
        slot.backoff_step = 0;
        slot.next_retry_at = None;
        slot.handshake = None;
        slot.active = Some(ActivePeerSession {
            epoch,
            route,
            cipher,
            assembler: ChunkAssembler::new(),
            next_message_id: 1,
            last_inbound_at: now,
            last_ping_at: now,
            ping_nonce: 0,
            next_push_seq: 1,
        });
        self.inbound.push_back(PeerInbound::PeerConnected {
            peer: peer_id.clone(),
            epoch,
        });
        if let Some((projects, summaries)) = self.cached_local_directory.clone() {
            let seq = if let Some(s) = self.peers.get_mut(peer_id)
                && let Some(a) = s.active.as_mut()
            {
                let cur = a.next_push_seq;
                a.next_push_seq = a.next_push_seq.saturating_add(1);
                cur
            } else {
                1
            };
            let _ = self.send_encrypted_wire(
                peer_id,
                &PeerWire::DirectoryPush {
                    seq,
                    projects,
                    summaries,
                },
            );
        }
        prior_failures
    }

    fn step_timers(
        &mut self,
        now: Instant,
        wall_ms: u64,
    ) -> (
        Vec<(RemoteCallResolver<PeerRpcResponse>, String)>,
        Vec<(RemoteCallResolver<PairedDevice>, String)>,
    ) {
        let mut failed_rpcs = Vec::new();
        let mut failed_joins = Vec::new();

        // Expire stale single-use pairing invites.
        self.active_invites
            .retain(|_, inv| !inv.is_expired(wall_ms));

        if !self.foreground || self.shutdown {
            return (failed_rpcs, failed_joins);
        }

        // 1. Manage Relay WebSocket lifecycle & auth timeout.
        let wanted_relay = self.desired_relay_url();
        match (&self.relay_state, &wanted_relay) {
            (_, None) => {
                if !matches!(self.relay_state, RelayLinkState::Disconnected) {
                    self.relay_state = RelayLinkState::Disconnected;
                    self.actions.push_back(DriverAction::CloseRelay);
                }
            }
            (RelayLinkState::Disconnected, Some(url)) => {
                if self.relay_next_retry_at.is_none_or(|t| now >= t) {
                    self.relay_state = RelayLinkState::Opening {
                        url: url.clone(),
                        started_at: now,
                    };
                    self.actions
                        .push_back(DriverAction::OpenRelay { url: url.clone() });
                }
            }
            (
                RelayLinkState::Opening { url, started_at }
                | RelayLinkState::AwaitingChallenge {
                    url, started_at, ..
                }
                | RelayLinkState::AwaitingAuthOk { url, started_at },
                Some(target),
            ) => {
                if url != target || now.saturating_duration_since(*started_at) >= HANDSHAKE_TIMEOUT
                {
                    let delay_ms = RECONNECT_BACKOFF_MS
                        [self.relay_backoff_step.min(RECONNECT_BACKOFF_MS.len() - 1)];
                    self.relay_backoff_step =
                        (self.relay_backoff_step + 1).min(RECONNECT_BACKOFF_MS.len() - 1);
                    self.relay_next_retry_at = Some(now + Duration::from_millis(delay_ms));
                    self.relay_state = RelayLinkState::Disconnected;
                    self.actions.push_back(DriverAction::CloseRelay);
                }
            }
            (RelayLinkState::Authenticated { url, .. }, Some(target)) => {
                if url != target {
                    self.relay_state = RelayLinkState::Disconnected;
                    self.actions.push_back(DriverAction::CloseRelay);
                }
            }
        }

        // 2. Drive pending `dl-pair://v1` Joiner handshakes.
        let relay_ready = matches!(self.relay_state, RelayLinkState::Authenticated { .. });
        let mut remaining_joins = Vec::with_capacity(self.pending_joins.len());
        for mut join in std::mem::take(&mut self.pending_joins) {
            if now.saturating_duration_since(join.started_at) >= HANDSHAKE_TIMEOUT {
                if let Some(cid) = join.direct_conn_id {
                    self.direct_conn_peers.remove(&cid);
                    self.actions
                        .push_back(DriverAction::CloseDirect { conn_id: cid });
                }
                failed_joins.push((
                    join.resolver,
                    "Pairing handshake timed out waiting for peer response".into(),
                ));
                continue;
            }
            if !join.sent {
                if let Some(conn_id) = join.direct_conn_id {
                    if self.direct_conn_peers.contains_key(&conn_id) {
                        let pkt = PeerTransportPacket::Handshake(
                            PeerHandshakePacket::PairingRequest(join.request.clone()),
                        );
                        if self
                            .send_packet_over_route(
                                &join.inviter_id,
                                PeerRoute::Direct { conn_id },
                                &pkt,
                            )
                            .is_ok()
                        {
                            join.sent = true;
                        }
                    }
                } else if relay_ready {
                    let pkt = PeerTransportPacket::Handshake(PeerHandshakePacket::PairingRequest(
                        join.request.clone(),
                    ));
                    if self
                        .send_packet_over_route(
                            &join.inviter_id,
                            PeerRoute::Relay {
                                channel_id: join.channel_id,
                            },
                            &pkt,
                        )
                        .is_ok()
                    {
                        join.sent = true;
                    }
                }
            }
            remaining_joins.push(join);
        }
        self.pending_joins = remaining_joins;

        // 3. Check active peer heartbeats (10s ping / 25s timeout), handshake timeouts, and auto-connect.
        let peer_ids: Vec<DeviceId> = self.paired.keys().cloned().collect();
        for peer_id in peer_ids {
            let mut timed_out_active = false;
            let mut needs_ping = false;
            let mut ping_nonce = 0u64;
            let mut timed_out_handshake = false;
            let mut timed_out_direct_open = None;

            if let Some(slot) = self.peers.get_mut(&peer_id) {
                if let Some((cid, started)) = slot.direct_conn_opening
                    && now.saturating_duration_since(started) >= HANDSHAKE_TIMEOUT
                {
                    slot.direct_conn_opening = None;
                    timed_out_direct_open = Some(cid);
                }
                if let Some(hs) = &slot.handshake {
                    let started = match hs {
                        HandshakeSlot::Initiating { started_at, .. }
                        | HandshakeSlot::Responding { started_at, .. } => *started_at,
                    };
                    if now.saturating_duration_since(started) >= HANDSHAKE_TIMEOUT {
                        timed_out_handshake = true;
                    }
                }
                if let Some(active) = &mut slot.active {
                    if now.saturating_duration_since(active.last_inbound_at) >= HEARTBEAT_TIMEOUT {
                        timed_out_active = true;
                    } else if now.saturating_duration_since(active.last_ping_at) >= PING_INTERVAL {
                        active.last_ping_at = now;
                        active.ping_nonce = active.ping_nonce.saturating_add(1);
                        ping_nonce = active.ping_nonce;
                        needs_ping = true;
                    }
                }
            }

            if let Some(cid) = timed_out_direct_open {
                self.direct_conn_peers.remove(&cid);
                self.actions
                    .push_back(DriverAction::CloseDirect { conn_id: cid });
            }

            if timed_out_active {
                failed_rpcs.extend(self.teardown_peer_session(
                    &peer_id,
                    "Peer heartbeat timed out (25s)",
                    now,
                    true,
                ));
                continue;
            }

            if timed_out_handshake {
                failed_rpcs.extend(self.teardown_peer_session(
                    &peer_id,
                    "Peer E2EE handshake timed out",
                    now,
                    true,
                ));
                continue;
            }

            if needs_ping {
                let _ = self.send_encrypted_wire(
                    &peer_id,
                    &PeerWire::Ping {
                        sent_at_ms: wall_ms,
                        nonce: ping_nonce,
                    },
                );
                continue;
            }

            // Auto-connect idle paired devices while foregrounded.
            let should_connect = self.relay_config.enabled
                && self.relay_config.auto_connect
                && self.peers.get(&peer_id).is_some_and(|s| {
                    s.active.is_none()
                        && s.handshake.is_none()
                        && s.next_retry_at.is_none_or(|t| now >= t)
                });
            if !should_connect {
                continue;
            }

            let Some(paired_info) = self.paired.get(&peer_id).cloned() else {
                continue;
            };

            // Prefer direct WebSocket if configured on the peer; otherwise use authenticated relay.
            let mut chosen_route = None;
            if let Some(direct_url) = &paired_info.direct_ws_url {
                let slot = self.peers.entry(peer_id.clone()).or_default();
                if let Some(open_cid) = slot.direct_conn_open {
                    chosen_route = Some(PeerRoute::Direct { conn_id: open_cid });
                } else if slot.direct_conn_opening.is_none() && !relay_ready {
                    let cid = self.next_conn_id;
                    self.next_conn_id += 1;
                    let slot = self.peers.entry(peer_id.clone()).or_default();
                    slot.direct_conn_opening = Some((cid, now));
                    self.inbound.push_back(PeerInbound::PeerConnecting {
                        peer: peer_id.clone(),
                    });
                    self.actions.push_back(DriverAction::OpenDirect {
                        conn_id: cid,
                        url: direct_url.clone(),
                        target_peer: peer_id.clone(),
                    });
                }
            }
            if chosen_route.is_none()
                && relay_ready
                && let Ok(channel_id) = random_bytes::<16>()
            {
                chosen_route = Some(PeerRoute::Relay { channel_id });
            }

            if let Some(route) = chosen_route
                && let Ok((initiator, init_msg)) =
                    SessionHandshakeInitiator::start(self.identity.clone(), paired_info)
            {
                let pkt =
                    PeerTransportPacket::Handshake(PeerHandshakePacket::SessionInit(init_msg));
                if self.send_packet_over_route(&peer_id, route, &pkt).is_ok() {
                    let slot = self.peers.entry(peer_id.clone()).or_default();
                    slot.handshake = Some(HandshakeSlot::Initiating {
                        route,
                        started_at: now,
                        state: initiator,
                    });
                    self.inbound.push_back(PeerInbound::PeerConnecting {
                        peer: peer_id.clone(),
                    });
                }
            }
        }

        (failed_rpcs, failed_joins)
    }

    fn on_socket_opened(&mut self, socket: SocketId, target_peer: Option<DeviceId>, now: Instant) {
        match socket {
            SocketId::Relay => {
                let url = match &self.relay_state {
                    RelayLinkState::Opening { url, .. } => url.clone(),
                    _ => self
                        .desired_relay_url()
                        .unwrap_or_else(|| "ws://relay".into()),
                };
                let hello = RelayHello::from_identity(&self.identity);
                if let Ok(bytes) = encode_relay_frame(&RelayControlFrame::Hello(hello.clone())) {
                    self.relay_state = RelayLinkState::AwaitingChallenge {
                        url,
                        hello,
                        started_at: now,
                    };
                    self.actions.push_back(DriverAction::SendRaw {
                        socket: SocketId::Relay,
                        bytes,
                    });
                }
            }
            SocketId::Direct(conn_id) => {
                self.direct_conn_peers.insert(conn_id, target_peer.clone());
                if let Some(peer_id) = target_peer
                    && let Some(slot) = self.peers.get_mut(&peer_id)
                {
                    if slot
                        .direct_conn_opening
                        .is_some_and(|(cid, _)| cid == conn_id)
                    {
                        slot.direct_conn_opening = None;
                    }
                    slot.direct_conn_open = Some(conn_id);
                }
            }
        }
    }

    fn on_socket_closed(
        &mut self,
        socket: SocketId,
        reason: &str,
        now: Instant,
    ) -> (
        Vec<(RemoteCallResolver<PeerRpcResponse>, String)>,
        Vec<(RemoteCallResolver<PairedDevice>, String)>,
    ) {
        let mut failed_rpcs = Vec::new();
        let mut failed_joins = Vec::new();
        match socket {
            SocketId::Relay => {
                self.relay_state = RelayLinkState::Disconnected;
                if self.foreground && !self.shutdown {
                    let delay_ms = RECONNECT_BACKOFF_MS
                        [self.relay_backoff_step.min(RECONNECT_BACKOFF_MS.len() - 1)];
                    self.relay_backoff_step =
                        (self.relay_backoff_step + 1).min(RECONNECT_BACKOFF_MS.len() - 1);
                    self.relay_next_retry_at = Some(now + Duration::from_millis(delay_ms));
                }
                let relay_peers: Vec<DeviceId> = self
                    .peers
                    .iter()
                    .filter(|(_, slot)| {
                        slot.active
                            .as_ref()
                            .is_some_and(|a| matches!(a.route, PeerRoute::Relay { .. }))
                            || slot.handshake.as_ref().is_some_and(|h| {
                                matches!(
                                    h,
                                    HandshakeSlot::Initiating {
                                        route: PeerRoute::Relay { .. },
                                        ..
                                    } | HandshakeSlot::Responding {
                                        route: PeerRoute::Relay { .. },
                                        ..
                                    }
                                )
                            })
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for pid in relay_peers {
                    failed_rpcs.extend(self.teardown_peer_session(&pid, reason, now, true));
                }
            }
            SocketId::Direct(conn_id) => {
                let maybe_peer = self.direct_conn_peers.remove(&conn_id).flatten();
                if let Some(pid) = maybe_peer {
                    if let Some(slot) = self.peers.get_mut(&pid) {
                        if slot.direct_conn_open == Some(conn_id) {
                            slot.direct_conn_open = None;
                        }
                        if slot
                            .direct_conn_opening
                            .is_some_and(|(cid, _)| cid == conn_id)
                        {
                            slot.direct_conn_opening = None;
                        }
                    }
                    let uses_conn = self.peers.get(&pid).is_some_and(|slot| {
                        slot.active
                            .as_ref()
                            .is_some_and(|a| a.route == PeerRoute::Direct { conn_id })
                            || slot.handshake.as_ref().is_some_and(|h| match h {
                                HandshakeSlot::Initiating { route, .. }
                                | HandshakeSlot::Responding { route, .. } => {
                                    *route == PeerRoute::Direct { conn_id }
                                }
                            })
                    });
                    if uses_conn {
                        failed_rpcs.extend(self.teardown_peer_session(&pid, reason, now, true));
                    }
                } else {
                    for slot in self.peers.values_mut() {
                        if slot
                            .direct_conn_opening
                            .is_some_and(|(cid, _)| cid == conn_id)
                        {
                            slot.direct_conn_opening = None;
                        }
                    }
                }
                let mut kept_joins = Vec::with_capacity(self.pending_joins.len());
                for join in std::mem::take(&mut self.pending_joins) {
                    if join.direct_conn_id == Some(conn_id) {
                        failed_joins.push((
                            join.resolver,
                            format!("Direct pairing connection closed: {reason}"),
                        ));
                    } else {
                        kept_joins.push(join);
                    }
                }
                self.pending_joins = kept_joins;
            }
        }
        (failed_rpcs, failed_joins)
    }

    fn on_raw_frame(
        &mut self,
        socket: SocketId,
        raw: &[u8],
        now: Instant,
        wall_ms: u64,
    ) -> (
        Vec<(RemoteCallResolver<PeerRpcResponse>, String)>,
        Vec<(
            RemoteCallResolver<PeerRpcResponse>,
            std::result::Result<PeerRpcResponse, String>,
        )>,
        Vec<(
            RemoteCallResolver<PairedDevice>,
            std::result::Result<PairedDevice, String>,
        )>,
    ) {
        let mut failed_rpcs = Vec::new();
        let mut settled_rpcs = Vec::new();
        let mut settled_joins = Vec::new();

        match socket {
            SocketId::Relay => {
                let Ok(frame) = decode_relay_frame(raw) else {
                    return (failed_rpcs, settled_rpcs, settled_joins);
                };
                match frame {
                    RelayControlFrame::Challenge(challenge) => {
                        if let RelayLinkState::AwaitingChallenge { url, hello, .. } =
                            &self.relay_state
                        {
                            let auth = RelayAuth::sign(&self.identity, &challenge);
                            if auth.verify(hello, &challenge).is_ok()
                                && let Ok(bytes) =
                                    encode_relay_frame(&RelayControlFrame::Auth(auth))
                            {
                                self.relay_state = RelayLinkState::AwaitingAuthOk {
                                    url: url.clone(),
                                    started_at: now,
                                };
                                self.actions.push_back(DriverAction::SendRaw {
                                    socket: SocketId::Relay,
                                    bytes,
                                });
                            }
                        }
                    }
                    RelayControlFrame::AuthOk { device_id } => {
                        if device_id == self.identity.device_id
                            && let RelayLinkState::AwaitingAuthOk { url, .. } = &self.relay_state
                        {
                            self.relay_backoff_step = 0;
                            self.relay_next_retry_at = None;
                            self.relay_state = RelayLinkState::Authenticated {
                                url: url.clone(),
                                last_rx_at: now,
                            };
                        }
                    }
                    RelayControlFrame::AuthError { .. } => {
                        self.relay_state = RelayLinkState::Disconnected;
                        self.actions.push_back(DriverAction::CloseRelay);
                    }
                    RelayControlFrame::Forward {
                        from,
                        to,
                        channel_id,
                        payload,
                    } => {
                        if to != self.identity.device_id || from == self.identity.device_id {
                            return (failed_rpcs, settled_rpcs, settled_joins);
                        }
                        if let RelayLinkState::Authenticated { last_rx_at, .. } =
                            &mut self.relay_state
                        {
                            *last_rx_at = now;
                        }
                        if let Ok(pkt) = PeerTransportPacket::from_wire_bytes(&payload) {
                            let (f, s, j) = self.handle_peer_packet(
                                Some(from),
                                PeerRoute::Relay { channel_id },
                                pkt,
                                now,
                                wall_ms,
                            );
                            failed_rpcs.extend(f);
                            settled_rpcs.extend(s);
                            settled_joins.extend(j);
                        }
                    }
                    RelayControlFrame::PeerUnreachable { peer, channel_id } => {
                        let matches_active = self.peers.get(&peer).is_some_and(|slot| {
                            slot.active
                                .as_ref()
                                .is_some_and(|a| a.route == PeerRoute::Relay { channel_id })
                                || slot.handshake.as_ref().is_some_and(|h| match h {
                                    HandshakeSlot::Initiating { route, .. }
                                    | HandshakeSlot::Responding { route, .. } => {
                                        *route == PeerRoute::Relay { channel_id }
                                    }
                                })
                        });
                        if matches_active {
                            failed_rpcs.extend(self.teardown_peer_session(
                                &peer,
                                "Peer unreachable on relay",
                                now,
                                true,
                            ));
                        }
                    }
                    RelayControlFrame::Hello(_) | RelayControlFrame::Auth(_) => {}
                }
            }
            SocketId::Direct(conn_id) => {
                let bound_peer = self.direct_conn_peers.get(&conn_id).cloned().flatten();
                if let Ok(pkt) = PeerTransportPacket::from_wire_bytes(raw) {
                    let (f, s, j) = self.handle_peer_packet(
                        bound_peer,
                        PeerRoute::Direct { conn_id },
                        pkt,
                        now,
                        wall_ms,
                    );
                    failed_rpcs.extend(f);
                    settled_rpcs.extend(s);
                    settled_joins.extend(j);
                }
            }
        }

        (failed_rpcs, settled_rpcs, settled_joins)
    }

    fn handle_peer_packet(
        &mut self,
        authenticated_from: Option<DeviceId>,
        route: PeerRoute,
        packet: PeerTransportPacket,
        now: Instant,
        wall_ms: u64,
    ) -> (
        Vec<(RemoteCallResolver<PeerRpcResponse>, String)>,
        Vec<(
            RemoteCallResolver<PeerRpcResponse>,
            std::result::Result<PeerRpcResponse, String>,
        )>,
        Vec<(
            RemoteCallResolver<PairedDevice>,
            std::result::Result<PairedDevice, String>,
        )>,
    ) {
        let mut failed_rpcs = Vec::new();
        let mut settled_rpcs = Vec::new();
        let mut settled_joins = Vec::new();

        match packet {
            PeerTransportPacket::Handshake(hs) => match hs {
                PeerHandshakePacket::PairingRequest(req) => {
                    if let Some(ref sender) = authenticated_from
                        && sender != &req.joiner_id
                    {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    }
                    let Some(invite) = self.active_invites.get(&req.psk_id).cloned() else {
                        let rej =
                            PeerTransportPacket::Handshake(PeerHandshakePacket::PairingRejected {
                                psk_id: req.psk_id,
                                message: "Pairing invite is unknown or already used".into(),
                            });
                        let _ = self.send_packet_over_route(&req.joiner_id, route, &rej);
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    };
                    match respond_to_pairing_request(
                        &self.identity,
                        &invite,
                        &req,
                        self.relay_config.advertise_direct_url.clone(),
                        self.relay_config.relay_url.clone(),
                        wall_ms,
                    ) {
                        Ok((paired_peer, accept_msg)) => {
                            // Single-use invite consumed only after valid PSK MAC + Ed25519 signature.
                            self.active_invites.remove(&req.psk_id);
                            if let PeerRoute::Direct { conn_id } = route {
                                self.direct_conn_peers
                                    .insert(conn_id, Some(paired_peer.device_id.clone()));
                            }
                            let peer_id = paired_peer.device_id.clone();
                            self.paired.insert(peer_id.clone(), paired_peer.clone());
                            let slot = self.peers.entry(peer_id.clone()).or_default();
                            if let PeerRoute::Direct { conn_id } = route {
                                slot.direct_conn_open = Some(conn_id);
                            }
                            self.inbound
                                .push_back(PeerInbound::DevicePaired { peer: paired_peer });
                            let pkt = PeerTransportPacket::Handshake(
                                PeerHandshakePacket::PairingAccept(accept_msg),
                            );
                            let _ = self.send_packet_over_route(&peer_id, route, &pkt);
                        }
                        Err(err) => {
                            let rej = PeerTransportPacket::Handshake(
                                PeerHandshakePacket::PairingRejected {
                                    psk_id: req.psk_id,
                                    message: format!("{err:#}"),
                                },
                            );
                            let _ = self.send_packet_over_route(&req.joiner_id, route, &rej);
                        }
                    }
                }
                PeerHandshakePacket::PairingAccept(acc) => {
                    if let Some(ref sender) = authenticated_from
                        && sender != &acc.inviter_id
                    {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    }
                    if let Some(pos) = self
                        .pending_joins
                        .iter()
                        .position(|j| j.request.psk_id == acc.psk_id)
                    {
                        let mut join = self.pending_joins.remove(pos);
                        if let Some(initiator) = join.initiator.take() {
                            match initiator.complete(&acc, wall_ms) {
                                Ok(paired_peer) => {
                                    let peer_id = paired_peer.device_id.clone();
                                    if let PeerRoute::Direct { conn_id } = route {
                                        self.direct_conn_peers
                                            .insert(conn_id, Some(peer_id.clone()));
                                    }
                                    self.paired.insert(peer_id.clone(), paired_peer.clone());
                                    let slot = self.peers.entry(peer_id.clone()).or_default();
                                    if let PeerRoute::Direct { conn_id } = route {
                                        slot.direct_conn_open = Some(conn_id);
                                    }
                                    self.inbound.push_back(PeerInbound::DevicePaired {
                                        peer: paired_peer.clone(),
                                    });
                                    settled_joins.push((join.resolver, Ok(paired_peer.clone())));
                                    // Immediately start 2-RTT E2EE session handshake over the same route.
                                    if let Ok((sess_init, init_msg)) =
                                        SessionHandshakeInitiator::start(
                                            self.identity.clone(),
                                            paired_peer,
                                        )
                                    {
                                        let pkt = PeerTransportPacket::Handshake(
                                            PeerHandshakePacket::SessionInit(init_msg),
                                        );
                                        if self
                                            .send_packet_over_route(&peer_id, route, &pkt)
                                            .is_ok()
                                        {
                                            let slot =
                                                self.peers.entry(peer_id.clone()).or_default();
                                            slot.handshake = Some(HandshakeSlot::Initiating {
                                                route,
                                                started_at: now,
                                                state: sess_init,
                                            });
                                        }
                                    }
                                }
                                Err(err) => {
                                    settled_joins.push((join.resolver, Err(format!("{err:#}"))));
                                }
                            }
                        }
                    }
                }
                PeerHandshakePacket::PairingRejected { psk_id, message } => {
                    if let Some(pos) = self
                        .pending_joins
                        .iter()
                        .position(|j| j.request.psk_id == psk_id)
                    {
                        let join = self.pending_joins.remove(pos);
                        settled_joins.push((join.resolver, Err(message)));
                    }
                }
                PeerHandshakePacket::SessionInit(init) => {
                    if let Some(ref sender) = authenticated_from
                        && sender != &init.initiator_id
                    {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    }
                    let Some(paired_peer) = self.paired.get(&init.initiator_id).cloned() else {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    };
                    // Simultaneous-open glare tie-breaker: smaller DeviceId stays Initiator.
                    let local_wins_glare = self.identity.device_id < init.initiator_id;
                    let has_outbound_init = self
                        .peers
                        .get(&init.initiator_id)
                        .and_then(|s| s.handshake.as_ref())
                        .is_some_and(|h| matches!(h, HandshakeSlot::Initiating { .. }));
                    if has_outbound_init && local_wins_glare {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    }
                    if let Ok((responder, resp_msg)) =
                        SessionHandshakeResponder::respond(&self.identity, paired_peer, &init)
                    {
                        if let PeerRoute::Direct { conn_id } = route {
                            self.direct_conn_peers
                                .insert(conn_id, Some(init.initiator_id.clone()));
                        }
                        let pkt = PeerTransportPacket::Handshake(PeerHandshakePacket::SessionResp(
                            resp_msg,
                        ));
                        if self
                            .send_packet_over_route(&init.initiator_id, route, &pkt)
                            .is_ok()
                        {
                            let slot = self.peers.entry(init.initiator_id.clone()).or_default();
                            slot.handshake = Some(HandshakeSlot::Responding {
                                route,
                                started_at: now,
                                state: responder,
                            });
                        }
                    }
                }
                PeerHandshakePacket::SessionResp(resp) => {
                    if let Some(ref sender) = authenticated_from
                        && sender != &resp.responder_id
                    {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    }
                    let peer_id = resp.responder_id.clone();
                    let auth_pkt = if let Some(slot) = self.peers.get_mut(&peer_id)
                        && let Some(HandshakeSlot::Initiating { state, .. }) = &mut slot.handshake
                    {
                        state.handle_resp(&resp).ok()
                    } else {
                        None
                    };
                    if let Some(auth_msg) = auth_pkt {
                        let pkt = PeerTransportPacket::Handshake(PeerHandshakePacket::SessionAuth(
                            auth_msg,
                        ));
                        let _ = self.send_packet_over_route(&peer_id, route, &pkt);
                    }
                }
                PeerHandshakePacket::SessionAuth(auth) => {
                    let Some(peer_id) = authenticated_from.or_else(|| {
                        self.peers
                            .iter()
                            .find_map(|(pid, slot)| match &slot.handshake {
                                Some(HandshakeSlot::Responding { state, .. })
                                    if state.session_tag() == &auth.session_tag =>
                                {
                                    Some(pid.clone())
                                }
                                _ => None,
                            })
                    }) else {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    };
                    let taken = self
                        .peers
                        .get_mut(&peer_id)
                        .and_then(|s| s.handshake.take());
                    if let Some(HandshakeSlot::Responding {
                        route: hs_route,
                        state,
                        ..
                    }) = taken
                        && let Ok((cipher, ready_msg)) = state.finalize(&auth)
                    {
                        let pkt = PeerTransportPacket::Handshake(
                            PeerHandshakePacket::SessionReady(ready_msg),
                        );
                        if self
                            .send_packet_over_route(&peer_id, hs_route, &pkt)
                            .is_ok()
                        {
                            failed_rpcs.extend(
                                self.establish_peer_session(&peer_id, hs_route, cipher, now),
                            );
                        }
                    }
                }
                PeerHandshakePacket::SessionReady(ready) => {
                    let Some(peer_id) = authenticated_from.or_else(|| {
                        self.peers
                            .iter()
                            .find_map(|(pid, slot)| match &slot.handshake {
                                Some(HandshakeSlot::Initiating { state, .. })
                                    if state.session_tag() == &ready.session_tag =>
                                {
                                    Some(pid.clone())
                                }
                                _ => None,
                            })
                    }) else {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    };
                    let taken = self
                        .peers
                        .get_mut(&peer_id)
                        .and_then(|s| s.handshake.take());
                    if let Some(HandshakeSlot::Initiating {
                        route: hs_route,
                        state,
                        ..
                    }) = taken
                        && let Ok(cipher) = state.finalize(&ready)
                    {
                        failed_rpcs
                            .extend(self.establish_peer_session(&peer_id, hs_route, cipher, now));
                    }
                }
                PeerHandshakePacket::SessionClose { reason } => {
                    if let Some(peer_id) = authenticated_from {
                        failed_rpcs
                            .extend(self.teardown_peer_session(&peer_id, &reason, now, true));
                    }
                }
            },
            PeerTransportPacket::Encrypted(envelope) => {
                let Some(peer_id) = authenticated_from.or_else(|| {
                    self.peers.iter().find_map(|(pid, slot)| {
                        slot.active
                            .as_ref()
                            .filter(|a| a.cipher.session_tag() == &envelope.session_tag)
                            .map(|_| pid.clone())
                    })
                }) else {
                    return (failed_rpcs, settled_rpcs, settled_joins);
                };

                let decoded = {
                    let Some(slot) = self.peers.get_mut(&peer_id) else {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    };
                    let Some(active) = slot.active.as_mut() else {
                        return (failed_rpcs, settled_rpcs, settled_joins);
                    };
                    match active
                        .assembler
                        .accept_envelope(&mut active.cipher, &envelope)
                    {
                        Ok(opt_wire) => {
                            active.last_inbound_at = now;
                            Ok((active.epoch, opt_wire))
                        }
                        Err(err) => Err(format!("{err:#}")),
                    }
                };

                match decoded {
                    Err(err_reason) => {
                        failed_rpcs.extend(self.teardown_peer_session(
                            &peer_id,
                            &format!("AEAD/chunk integrity error: {err_reason}"),
                            now,
                            true,
                        ));
                    }
                    Ok((epoch, Some(wire))) => match wire {
                        PeerWire::Ping { sent_at_ms, nonce } => {
                            let _ = self.send_encrypted_wire(
                                &peer_id,
                                &PeerWire::Pong {
                                    echo_sent_at_ms: sent_at_ms,
                                    nonce,
                                },
                            );
                        }
                        PeerWire::Pong { .. } => {}
                        PeerWire::DirectoryPush {
                            seq,
                            projects,
                            summaries,
                        } => {
                            self.inbound.push_back(PeerInbound::DirectoryPush {
                                peer: peer_id,
                                epoch,
                                seq,
                                projects,
                                summaries,
                            });
                        }
                        PeerWire::SessionDetailPush { seq, detail } => {
                            self.inbound.push_back(PeerInbound::SessionDetailPush {
                                peer: peer_id,
                                epoch,
                                seq,
                                detail,
                            });
                        }
                        PeerWire::RpcRequest { call_id, request } => {
                            self.inbound.push_back(PeerInbound::RpcRequest {
                                peer: peer_id,
                                epoch,
                                call_id,
                                request,
                            });
                        }
                        PeerWire::RpcResponse { call_id, result } => {
                            if let Some(entry) = self.pending_rpcs.get(&call_id)
                                && entry.peer == peer_id
                                && entry.epoch == epoch
                                && let Some(owned) = self.pending_rpcs.remove(&call_id)
                            {
                                settled_rpcs.push((owned.resolver, result));
                            }
                        }
                    },
                    Ok((_, None)) => {}
                }
            }
        }

        (failed_rpcs, settled_rpcs, settled_joins)
    }
}

// ============================================================================
// Public `PeerTransportHandle` (Send + Sync on both Native and `wasm32`)
// ============================================================================

#[derive(Clone)]
pub struct PeerTransportHandle {
    state: Arc<Mutex<SharedTransportState>>,
    pump_signal: Arc<AtomicU64>,
    observed_signal: Arc<AtomicU64>,
    #[cfg(not(target_family = "wasm"))]
    wake: Arc<(Mutex<bool>, Condvar)>,
    #[cfg(target_family = "wasm")]
    wasm_loop_running: Arc<AtomicBool>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<PeerTransportHandle>();
    assert_send_sync::<RemoteCall<PeerRpcResponse>>();
};

impl PeerTransportHandle {
    pub fn new(
        identity: DeviceIdentity,
        relay_config: RelayConfig,
        paired_devices: Vec<PairedDevice>,
        foreground: bool,
    ) -> Self {
        let state = Arc::new(Mutex::new(SharedTransportState::new(
            identity,
            relay_config,
            paired_devices,
            foreground,
        )));
        let handle = Self {
            state,
            pump_signal: Arc::new(AtomicU64::new(0)),
            observed_signal: Arc::new(AtomicU64::new(0)),
            #[cfg(not(target_family = "wasm"))]
            wake: Arc::new((Mutex::new(false), Condvar::new())),
            #[cfg(target_family = "wasm")]
            wasm_loop_running: Arc::new(AtomicBool::new(false)),
        };
        handle.start_worker();
        handle
    }

    fn notify_worker(&self) {
        #[cfg(not(target_family = "wasm"))]
        {
            let (lock, cvar) = &*self.wake;
            let mut notified = lock.lock().unwrap_or_else(|e| e.into_inner());
            *notified = true;
            cvar.notify_all();
        }
        #[cfg(target_family = "wasm")]
        {
            self.ensure_wasm_worker();
        }
    }

    fn signal_pump(&self) {
        self.pump_signal.fetch_add(1, Ordering::Release);
    }

    fn start_worker(&self) {
        #[cfg(not(target_family = "wasm"))]
        {
            let worker_handle = self.clone();
            let _ = thread::Builder::new()
                .name("dl-peer-transport".into())
                .spawn(move || native_transport_loop(worker_handle));
        }
        #[cfg(target_family = "wasm")]
        {
            self.ensure_wasm_worker();
        }
    }

    /// Transitions transport foreground mode. Suspending (`false`) immediately
    /// closes active sockets and fails all in-flight `RemoteCall`s.
    pub fn set_foreground(&self, foreground: bool) {
        let mut to_fail_rpcs = Vec::new();
        let mut to_fail_joins = Vec::new();
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.foreground == foreground {
                return;
            }
            guard.foreground = foreground;
            if !foreground {
                let (rpcs, joins) = guard.teardown_all("Backend suspended", Instant::now());
                to_fail_rpcs = rpcs;
                to_fail_joins = joins;
            }
        }
        for (resolver, msg) in to_fail_rpcs {
            resolver.resolve(Err(msg));
        }
        for (resolver, msg) in to_fail_joins {
            resolver.resolve(Err(msg));
        }
        self.signal_pump();
        self.notify_worker();
    }

    pub fn update_identity(&self, identity: DeviceIdentity) {
        let (to_fail_rpcs, to_fail_joins) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let changed_id = guard.identity.device_id != identity.device_id;
            guard.identity = identity;
            if changed_id {
                guard.teardown_all("Local device identity rotated", Instant::now())
            } else {
                (Vec::new(), Vec::new())
            }
        };
        for (resolver, msg) in to_fail_rpcs {
            resolver.resolve(Err(msg));
        }
        for (resolver, msg) in to_fail_joins {
            resolver.resolve(Err(msg));
        }
        self.notify_worker();
    }

    pub fn update_relay_config(&self, config: RelayConfig) {
        let to_fail = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let disabling = !config.enabled && guard.relay_config.enabled;
            guard.relay_config = config;
            guard.relay_backoff_step = 0;
            guard.relay_next_retry_at = None;
            if disabling {
                let (rpcs, _) = guard.teardown_all("Cross-device network disabled", Instant::now());
                rpcs
            } else {
                Vec::new()
            }
        };
        for (resolver, msg) in to_fail {
            resolver.resolve(Err(msg));
        }
        self.signal_pump();
        self.notify_worker();
    }

    pub fn upsert_paired_device(&self, peer: PairedDevice) {
        if !peer.is_valid() {
            return;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if peer.device_id == guard.identity.device_id {
                return;
            }
            guard.peers.entry(peer.device_id.clone()).or_default();
            guard.paired.insert(peer.device_id.clone(), peer);
        }
        self.notify_worker();
    }

    pub fn remove_paired_device(&self, peer_id: &DeviceId) {
        let to_fail = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.paired.remove(peer_id);
            let failed =
                guard.teardown_peer_session(peer_id, "Device was unpaired", Instant::now(), false);
            guard.peers.remove(peer_id);
            failed
        };
        for (resolver, msg) in to_fail {
            resolver.resolve(Err(msg));
        }
        self.signal_pump();
        self.notify_worker();
    }

    /// Registers a locally generated `dl-pair://v1` invite for single-use acceptance.
    pub fn register_pairing_invite(&self, invite: PairingInvite) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if invite.inviter_id == guard.identity.device_id && !invite.is_expired(now_ms()) {
                guard.active_invites.insert(invite.psk_id(), invite);
            }
        }
        self.notify_worker();
    }

    /// Initiates a PSK-bound signed X25519 pairing handshake using a parsed
    /// `dl-pair://v1` invite, returning a non-blocking `RemoteCall<PairedDevice>`.
    pub fn pair_with_invite(&self, invite: PairingInvite) -> Result<RemoteCall<PairedDevice>> {
        let wall_ms = now_ms();
        invite.verify(wall_ms)?;
        let inviter_id = invite.inviter_id.clone();

        let call = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(
                guard.foreground && !guard.shutdown,
                "Cannot pair devices while backend is suspended"
            );
            let (initiator, request) = PairingInitiatorState::start(
                &guard.identity,
                invite.clone(),
                guard.relay_config.advertise_direct_url.clone(),
                guard.relay_config.relay_url.clone(),
                wall_ms,
            )?;
            let call_id = guard.alloc_call_id();
            let channel_id = random_bytes::<16>()?;
            let (call, resolver) = RemoteCall::pending(inviter_id.clone(), 0, call_id);

            let direct_conn_id = if let Some(direct_url) = &invite.direct_ws_url {
                let cid = guard.alloc_conn_id();
                guard.actions.push_back(DriverAction::OpenDirect {
                    conn_id: cid,
                    url: direct_url.clone(),
                    target_peer: inviter_id.clone(),
                });
                Some(cid)
            } else {
                None
            };

            guard.pending_joins.push(PendingPairingJoin {
                inviter_id,
                channel_id,
                direct_conn_id,
                use_relay_url: invite.relay_url.clone(),
                sent: false,
                started_at: Instant::now(),
                initiator: Some(initiator),
                request,
                resolver,
            });
            call
        };
        self.notify_worker();
        Ok(call)
    }

    /// Sends an RPC request strictly fenced to `(peer, epoch)`. If the peer is
    /// offline or has rotated to a different epoch, returns an immediately
    /// failed `RemoteCall`.
    pub fn send_rpc(
        &self,
        peer: &DeviceId,
        epoch: u64,
        request: PeerRpcRequest,
    ) -> RemoteCall<PeerRpcResponse> {
        let call = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let call_id = guard.alloc_call_id();
            if !guard.foreground || guard.shutdown {
                return RemoteCall::failed(
                    peer.clone(),
                    epoch,
                    call_id,
                    "Peer transport is suspended",
                );
            }
            let current_epoch = guard
                .peers
                .get(peer)
                .and_then(|s| s.active.as_ref())
                .map(|a| a.epoch);
            if current_epoch != Some(epoch) {
                return RemoteCall::failed(
                    peer.clone(),
                    epoch,
                    call_id,
                    "Peer is offline or epoch has changed",
                );
            }
            let wire = PeerWire::RpcRequest { call_id, request };
            if let Err(err) = guard.send_encrypted_wire(peer, &wire) {
                return RemoteCall::failed(peer.clone(), epoch, call_id, format!("{err:#}"));
            }
            let (call, resolver) = RemoteCall::pending(peer.clone(), epoch, call_id);
            guard.pending_rpcs.insert(
                call_id,
                PendingRpcEntry {
                    peer: peer.clone(),
                    epoch,
                    resolver,
                },
            );
            call
        };
        self.notify_worker();
        call
    }

    /// Sends an encrypted RPC response back to `(peer, epoch)`. Drops silently if
    /// the peer disconnected or moved to another epoch.
    pub fn send_rpc_response(
        &self,
        peer: &DeviceId,
        epoch: u64,
        call_id: u64,
        result: std::result::Result<PeerRpcResponse, String>,
    ) -> bool {
        let sent = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let matches_epoch = guard
                .peers
                .get(peer)
                .and_then(|s| s.active.as_ref())
                .is_some_and(|a| a.epoch == epoch);
            if !matches_epoch {
                return false;
            }
            guard
                .send_encrypted_wire(peer, &PeerWire::RpcResponse { call_id, result })
                .is_ok()
        };
        if sent {
            self.notify_worker();
        }
        sent
    }

    /// Caches and broadcasts this device's latest `DirectoryPush` to every
    /// currently online paired peer.
    pub fn broadcast_directory(
        &self,
        projects: Vec<Project>,
        summaries: Vec<RemoteSessionSummary>,
    ) {
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.cached_local_directory = Some((projects.clone(), summaries.clone()));
            let online_peers: Vec<(DeviceId, u64)> = guard
                .peers
                .iter_mut()
                .filter_map(|(pid, slot)| {
                    let active = slot.active.as_mut()?;
                    let seq = active.next_push_seq;
                    active.next_push_seq = active.next_push_seq.saturating_add(1);
                    Some((pid.clone(), seq))
                })
                .collect();
            for (pid, seq) in online_peers {
                let _ = guard.send_encrypted_wire(
                    &pid,
                    &PeerWire::DirectoryPush {
                        seq,
                        projects: projects.clone(),
                        summaries: summaries.clone(),
                    },
                );
            }
        }
        self.notify_worker();
    }

    pub fn push_directory(
        &self,
        peer: &DeviceId,
        epoch: u64,
        seq: Option<u64>,
        projects: Vec<Project>,
        summaries: Vec<RemoteSessionSummary>,
    ) -> bool {
        let ok = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = guard.peers.get_mut(peer).and_then(|s| s.active.as_mut()) else {
                return false;
            };
            if active.epoch != epoch {
                return false;
            }
            let effective_seq = match seq {
                Some(explicit) if explicit >= active.next_push_seq => {
                    active.next_push_seq = explicit.saturating_add(1);
                    explicit
                }
                _ => {
                    let allocated = active.next_push_seq;
                    active.next_push_seq = active.next_push_seq.saturating_add(1);
                    allocated
                }
            };
            guard
                .send_encrypted_wire(
                    peer,
                    &PeerWire::DirectoryPush {
                        seq: effective_seq,
                        projects,
                        summaries,
                    },
                )
                .is_ok()
        };
        if ok {
            self.notify_worker();
        }
        ok
    }

    pub fn push_session_detail(
        &self,
        peer: &DeviceId,
        epoch: u64,
        seq: Option<u64>,
        detail: RemoteSessionDetail,
    ) -> bool {
        let ok = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(active) = guard.peers.get_mut(peer).and_then(|s| s.active.as_mut()) else {
                return false;
            };
            if active.epoch != epoch {
                return false;
            }
            let effective_seq = match seq {
                Some(explicit) if explicit >= active.next_push_seq => {
                    active.next_push_seq = explicit.saturating_add(1);
                    explicit
                }
                _ => {
                    let allocated = active.next_push_seq;
                    active.next_push_seq = active.next_push_seq.saturating_add(1);
                    allocated
                }
            };
            guard
                .send_encrypted_wire(
                    peer,
                    &PeerWire::SessionDetailPush {
                        seq: effective_seq,
                        detail: Box::new(detail),
                    },
                )
                .is_ok()
        };
        if ok {
            self.notify_worker();
        }
        ok
    }

    /// Explicitly fences and fails any pending `RemoteCall`s for `(peer, epoch)`.
    pub fn fail_peer_epoch(&self, peer: &DeviceId, epoch: Option<u64>, reason: &str) {
        let to_fail = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.fail_pending_rpcs(peer, epoch, reason)
        };
        for (resolver, msg) in to_fail {
            resolver.resolve(Err(msg));
        }
    }

    pub fn needs_pump(&self) -> bool {
        if self.pump_signal.load(Ordering::Acquire) != self.observed_signal.load(Ordering::Acquire)
        {
            return true;
        }
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !guard.inbound.is_empty()
    }

    pub fn drain_inbound(&self) -> Vec<PeerInbound> {
        let cur = self.pump_signal.load(Ordering::Acquire);
        self.observed_signal.store(cur, Ordering::Release);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.inbound.drain(..).collect()
    }

    pub fn shutdown(&self) {
        let (to_fail_rpcs, to_fail_joins) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.foreground = false;
            guard.teardown_all("Peer transport shut down", Instant::now())
        };
        for (resolver, msg) in to_fail_rpcs {
            resolver.resolve(Err(msg));
        }
        for (resolver, msg) in to_fail_joins {
            resolver.resolve(Err(msg));
        }
        self.notify_worker();
    }

    // ------------------------------------------------------------------------
    // Typed Fenced RPC Convenience Helpers
    // ------------------------------------------------------------------------

    pub fn subscribe_session(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
    ) -> RemoteCall<Option<RemoteSessionDetail>> {
        self.send_rpc(peer, epoch, PeerRpcRequest::SubscribeSession { core })
            .map(|resp| match resp {
                PeerRpcResponse::Subscribed { detail, .. } => Ok(detail.map(|b| *b)),
                PeerRpcResponse::Ack => Ok(None),
                _ => Err("Unexpected response to SubscribeSession".into()),
            })
    }

    pub fn unsubscribe_session(&self, peer: &DeviceId, epoch: u64, core: Actor) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::UnsubscribeSession { core })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to UnsubscribeSession".into()),
            })
    }

    pub fn submit_prompt(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
        body: Body,
    ) -> RemoteCall<u64> {
        self.send_rpc(peer, epoch, PeerRpcRequest::SubmitPrompt { core, body })
            .map(|resp| match resp {
                PeerRpcResponse::Submitted { key } => Ok(key),
                _ => Err("Unexpected response to SubmitPrompt".into()),
            })
    }

    pub fn follow_prompt(
        &self,
        peer: &DeviceId,
        epoch: u64,
        request: Request,
        body: Body,
    ) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::FollowPrompt { request, body })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to FollowPrompt".into()),
            })
    }

    pub fn attach_text(&self, peer: &DeviceId, epoch: u64, text: String) -> RemoteCall<u64> {
        self.send_rpc(peer, epoch, PeerRpcRequest::AttachText { text })
            .map(|resp| match resp {
                PeerRpcResponse::AttachedText { id } => Ok(id),
                _ => Err("Unexpected response to AttachText".into()),
            })
    }

    pub fn edit_message(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
        key: u64,
        ordinal: usize,
        text: String,
        mode: RemoteEditMode,
    ) -> RemoteCall<Request> {
        self.send_rpc(
            peer,
            epoch,
            PeerRpcRequest::EditMessage {
                core,
                key,
                ordinal,
                text,
                mode,
            },
        )
        .map(|resp| match resp {
            PeerRpcResponse::EditedMessage { request } => Ok(request),
            _ => Err("Unexpected response to EditMessage".into()),
        })
    }

    pub fn stop_session(&self, peer: &DeviceId, epoch: u64, core: Actor) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::StopSession { core })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to StopSession".into()),
            })
    }

    pub fn cancel_request(&self, peer: &DeviceId, epoch: u64, request: Request) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::CancelRequest { request })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to CancelRequest".into()),
            })
    }

    pub fn review_command(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
        review_id: u64,
        decision: RemoteCommandDecision,
    ) -> RemoteCall<bool> {
        self.send_rpc(
            peer,
            epoch,
            PeerRpcRequest::ReviewCommand {
                core,
                review_id,
                decision,
            },
        )
        .map(|resp| match resp {
            PeerRpcResponse::CommandReviewed { applied } => Ok(applied),
            _ => Err("Unexpected response to ReviewCommand".into()),
        })
    }

    pub fn set_terminal_mode(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
        mode: RemoteTerminalMode,
    ) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::SetTerminalMode { core, mode })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to SetTerminalMode".into()),
            })
    }

    pub fn rename_session(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
        title: String,
    ) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::RenameSession { core, title })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to RenameSession".into()),
            })
    }

    pub fn move_session(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
        binding: SessionBinding,
    ) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::MoveSession { core, binding })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to MoveSession".into()),
            })
    }

    pub fn archive_session(&self, peer: &DeviceId, epoch: u64, core: Actor) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::ArchiveSession { core })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to ArchiveSession".into()),
            })
    }

    pub fn restore_session(&self, peer: &DeviceId, epoch: u64, core: Actor) -> RemoteCall<()> {
        self.send_rpc(peer, epoch, PeerRpcRequest::RestoreSession { core })
            .map(|resp| match resp {
                PeerRpcResponse::Ack => Ok(()),
                _ => Err("Unexpected response to RestoreSession".into()),
            })
    }

    pub fn read_attachment(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
        source: RemoteAttachmentSource,
        attachment_id: u64,
    ) -> RemoteCall<String> {
        self.send_rpc(
            peer,
            epoch,
            PeerRpcRequest::ReadAttachment {
                core,
                source,
                attachment_id,
            },
        )
        .map(|resp| match resp {
            PeerRpcResponse::AttachmentContent { text } => Ok(text),
            _ => Err("Unexpected response to ReadAttachment".into()),
        })
    }

    pub fn read_terminal_output(
        &self,
        peer: &DeviceId,
        epoch: u64,
        core: Actor,
        output_id: String,
        cursor: u64,
    ) -> RemoteCall<TerminalOutputPage> {
        self.send_rpc(
            peer,
            epoch,
            PeerRpcRequest::ReadTerminalOutput {
                core,
                output_id,
                cursor,
            },
        )
        .map(|resp| match resp {
            PeerRpcResponse::TerminalOutputPage { page } => Ok(page),
            _ => Err("Unexpected response to ReadTerminalOutput".into()),
        })
    }

    pub fn export_fork(
        &self,
        peer: &DeviceId,
        epoch: u64,
        source: Actor,
        point: RemoteForkPoint,
    ) -> RemoteCall<ExportedTranscript> {
        self.send_rpc(peer, epoch, PeerRpcRequest::ExportFork { source, point })
            .map(|resp| match resp {
                PeerRpcResponse::ForkExported { transcript } => Ok(transcript),
                _ => Err("Unexpected response to ExportFork".into()),
            })
    }

    pub fn import_fork(
        &self,
        peer: &DeviceId,
        epoch: u64,
        binding: SessionBinding,
        transcript: ExportedTranscript,
    ) -> RemoteCall<SessionRef> {
        let target_owner = peer.clone();
        self.send_rpc(
            peer,
            epoch,
            PeerRpcRequest::ImportFork {
                binding,
                transcript,
            },
        )
        .map(move |resp| match resp {
            PeerRpcResponse::ForkImported { core } => Ok(SessionRef::new(target_owner, core)),
            _ => Err("Unexpected response to ImportFork".into()),
        })
    }
}

// ============================================================================
// Native Backend Driver (`tungstenite` WS/WSS + Self-Hosted Zero-Trust Relay)
// ============================================================================

#[cfg(not(target_family = "wasm"))]
enum NativeWs {
    Client(WebSocket<MaybeTlsStream<TcpStream>>),
    Server(WebSocket<TcpStream>),
}

#[cfg(not(target_family = "wasm"))]
fn configure_tcp_nonblocking(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_nonblocking(true);
}

#[cfg(not(target_family = "wasm"))]
impl NativeWs {
    fn connect_nonblocking(url: &str) -> Result<Self> {
        let (mut ws, _) = tungstenite::connect(url)
            .with_context(|| format!("WebSocket connection to {url} failed"))?;
        match ws.get_mut() {
            MaybeTlsStream::Plain(tcp) => configure_tcp_nonblocking(tcp),
            MaybeTlsStream::Rustls(tls) => configure_tcp_nonblocking(&tls.sock),
            _ => {}
        }
        Ok(Self::Client(ws))
    }

    fn accept_nonblocking(stream: TcpStream) -> Result<Self> {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut ws = tungstenite::accept(stream).context("Direct WebSocket handshake failed")?;
        let _ = ws.get_mut().set_read_timeout(None);
        configure_tcp_nonblocking(ws.get_mut());
        Ok(Self::Server(ws))
    }

    fn flush_bounded(&mut self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let res = match self {
                Self::Client(ws) => ws.flush(),
                Self::Server(ws) => ws.flush(),
            };
            match res {
                Ok(()) => return Ok(()),
                Err(tungstenite::Error::Io(err))
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    if Instant::now() >= deadline {
                        bail!("WebSocket write flush timed out");
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    fn send_binary(&mut self, payload: Vec<u8>) -> Result<()> {
        let msg = WsMessage::Binary(payload.into());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let res = match self {
                Self::Client(ws) => ws.write(msg.clone()),
                Self::Server(ws) => ws.write(msg.clone()),
            };
            match res {
                Ok(()) => return self.flush_bounded(),
                Err(tungstenite::Error::Io(err))
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    if Instant::now() >= deadline {
                        bail!("WebSocket write timed out");
                    }
                    let _ = self.flush_bounded();
                    thread::sleep(Duration::from_millis(2));
                }
                Err(tungstenite::Error::WriteBufferFull(_)) => {
                    self.flush_bounded()?;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }

    fn poll_read(&mut self) -> std::result::Result<Option<Vec<u8>>, String> {
        let res = match self {
            Self::Client(ws) => ws.read(),
            Self::Server(ws) => ws.read(),
        };
        match res {
            Ok(WsMessage::Binary(b)) => Ok(Some(b.to_vec())),
            Ok(WsMessage::Text(t)) => Ok(Some(t.as_bytes().to_vec())),
            Ok(WsMessage::Ping(_)) => {
                let _ = self.flush_bounded();
                Ok(None)
            }
            Ok(WsMessage::Pong(_) | WsMessage::Frame(_)) => Ok(None),
            Ok(WsMessage::Close(_)) => Err("Remote WebSocket closed".into()),
            Err(tungstenite::Error::Io(err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                Ok(None)
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                Err("WebSocket closed".into())
            }
            Err(err) => Err(format!("{err}")),
        }
    }

    fn close_gracefully(&mut self) {
        match self {
            Self::Client(ws) => {
                let _ = ws.close(None);
                let _ = ws.flush();
            }
            Self::Server(ws) => {
                let _ = ws.close(None);
                let _ = ws.flush();
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
enum PendingDialResult {
    Relay(Result<NativeWs>),
    Direct {
        conn_id: u64,
        target_peer: DeviceId,
        result: Result<NativeWs>,
    },
    InboundDirect(Result<NativeWs>),
}

#[cfg(not(target_family = "wasm"))]
fn native_transport_loop(handle: PeerTransportHandle) {
    let mut relay_ws: Option<NativeWs> = None;
    let mut direct_ws: BTreeMap<u64, NativeWs> = BTreeMap::new();
    let mut direct_listener: Option<(String, TcpListener)> = None;
    let (dial_tx, dial_rx) = mpsc::channel::<PendingDialResult>();

    loop {
        let now = Instant::now();
        let wall_ms = now_ms();

        // 1. Drain completed background TCP/TLS WebSocket handshakes.
        while let Ok(dialed) = dial_rx.try_recv() {
            match dialed {
                PendingDialResult::Relay(Ok(ws)) => {
                    relay_ws = Some(ws);
                    let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.on_socket_opened(SocketId::Relay, None, Instant::now());
                }
                PendingDialResult::Relay(Err(err)) => {
                    let (rpcs, joins) = {
                        let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.on_socket_closed(
                            SocketId::Relay,
                            &format!("Relay connect failed: {err:#}"),
                            Instant::now(),
                        )
                    };
                    for (r, m) in rpcs {
                        r.resolve(Err(m));
                    }
                    for (r, m) in joins {
                        r.resolve(Err(m));
                    }
                    handle.signal_pump();
                }
                PendingDialResult::Direct {
                    conn_id,
                    target_peer,
                    result: Ok(ws),
                } => {
                    direct_ws.insert(conn_id, ws);
                    let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.on_socket_opened(
                        SocketId::Direct(conn_id),
                        Some(target_peer),
                        Instant::now(),
                    );
                }
                PendingDialResult::Direct {
                    conn_id,
                    result: Err(err),
                    ..
                } => {
                    let (rpcs, joins) = {
                        let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.on_socket_closed(
                            SocketId::Direct(conn_id),
                            &format!("Direct connect failed: {err:#}"),
                            Instant::now(),
                        )
                    };
                    for (r, m) in rpcs {
                        r.resolve(Err(m));
                    }
                    for (r, m) in joins {
                        r.resolve(Err(m));
                    }
                    handle.signal_pump();
                }
                PendingDialResult::InboundDirect(Ok(ws)) => {
                    let conn_id = {
                        let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                        let cid = guard.alloc_conn_id();
                        guard.on_socket_opened(SocketId::Direct(cid), None, Instant::now());
                        cid
                    };
                    direct_ws.insert(conn_id, ws);
                }
                PendingDialResult::InboundDirect(Err(_)) => {}
            }
        }

        // 2. Step protocol timers & drain driver actions.
        let (
            is_shutdown,
            foreground,
            want_listen_addr,
            actions,
            timer_rpcs,
            timer_joins,
            had_inbound,
        ) = {
            let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
            let (tr, tj) = guard.step_timers(now, wall_ms);
            let listen = if guard.foreground && !guard.shutdown && guard.relay_config.enabled {
                guard.relay_config.direct_listen_addr.clone()
            } else {
                None
            };
            let acts: Vec<DriverAction> = guard.actions.drain(..).collect();
            (
                guard.shutdown,
                guard.foreground,
                listen,
                acts,
                tr,
                tj,
                !guard.inbound.is_empty(),
            )
        };

        for (r, m) in timer_rpcs {
            r.resolve(Err(m));
        }
        for (r, m) in timer_joins {
            r.resolve(Err(m));
        }
        if had_inbound {
            handle.signal_pump();
        }

        if is_shutdown {
            if let Some(mut ws) = relay_ws.take() {
                ws.close_gracefully();
            }
            for (_, mut ws) in std::mem::take(&mut direct_ws) {
                ws.close_gracefully();
            }
            break;
        }

        // 3. Maintain optional direct listener when configured.
        match (&direct_listener, &want_listen_addr) {
            (_, None) => {
                direct_listener = None;
            }
            (Some((bound, _)), Some(wanted)) if bound != wanted => {
                direct_listener = None;
            }
            (None, Some(wanted)) => {
                if let Ok(listener) = TcpListener::bind(wanted.as_str()) {
                    let _ = listener.set_nonblocking(true);
                    direct_listener = Some((wanted.clone(), listener));
                }
            }
            _ => {}
        }

        if let Some((_, listener)) = &direct_listener {
            while let Ok((stream, _)) = listener.accept() {
                let tx = dial_tx.clone();
                let _ = thread::spawn(move || {
                    let _ = tx.send(PendingDialResult::InboundDirect(
                        NativeWs::accept_nonblocking(stream),
                    ));
                });
            }
        }

        // 4. Execute outbound driver actions.
        let mut closed_sockets: Vec<(SocketId, String)> = Vec::new();
        for action in actions {
            match action {
                DriverAction::OpenRelay { url } => {
                    if let Some(mut old) = relay_ws.take() {
                        old.close_gracefully();
                    }
                    let tx = dial_tx.clone();
                    let _ = thread::spawn(move || {
                        let _ = tx.send(PendingDialResult::Relay(NativeWs::connect_nonblocking(
                            &url,
                        )));
                    });
                }
                DriverAction::CloseRelay => {
                    if let Some(mut old) = relay_ws.take() {
                        old.close_gracefully();
                    }
                }
                DriverAction::OpenDirect {
                    conn_id,
                    url,
                    target_peer,
                } => {
                    if let Some(mut old) = direct_ws.remove(&conn_id) {
                        old.close_gracefully();
                    }
                    let tx = dial_tx.clone();
                    let _ = thread::spawn(move || {
                        let _ = tx.send(PendingDialResult::Direct {
                            conn_id,
                            target_peer,
                            result: NativeWs::connect_nonblocking(&url),
                        });
                    });
                }
                DriverAction::CloseDirect { conn_id } => {
                    if let Some(mut old) = direct_ws.remove(&conn_id) {
                        old.close_gracefully();
                    }
                }
                DriverAction::SendRaw { socket, bytes } => match socket {
                    SocketId::Relay => {
                        if let Some(ws) = relay_ws.as_mut()
                            && let Err(err) = ws.send_binary(bytes)
                        {
                            closed_sockets.push((SocketId::Relay, format!("{err:#}")));
                        }
                    }
                    SocketId::Direct(conn_id) => {
                        if let Some(ws) = direct_ws.get_mut(&conn_id)
                            && let Err(err) = ws.send_binary(bytes)
                        {
                            closed_sockets.push((SocketId::Direct(conn_id), format!("{err:#}")));
                        }
                    }
                },
            }
        }

        // 5. Non-blocking read from Relay and Direct WebSockets.
        let mut did_io = false;
        if let Some(ws) = relay_ws.as_mut() {
            loop {
                match ws.poll_read() {
                    Ok(Some(frame)) => {
                        did_io = true;
                        let (failed, settled_rpcs, settled_joins, new_inbound) = {
                            let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                            let before = guard.inbound.len();
                            let (f, s, j) = guard.on_raw_frame(
                                SocketId::Relay,
                                &frame,
                                Instant::now(),
                                now_ms(),
                            );
                            (f, s, j, guard.inbound.len() > before)
                        };
                        for (r, m) in failed {
                            r.resolve(Err(m));
                        }
                        for (r, res) in settled_rpcs {
                            r.resolve(res);
                        }
                        for (r, res) in settled_joins {
                            r.resolve(res);
                        }
                        if new_inbound {
                            handle.signal_pump();
                        }
                    }
                    Ok(None) => break,
                    Err(reason) => {
                        closed_sockets.push((SocketId::Relay, reason));
                        break;
                    }
                }
            }
        }

        let conn_ids: Vec<u64> = direct_ws.keys().copied().collect();
        for conn_id in conn_ids {
            if let Some(ws) = direct_ws.get_mut(&conn_id) {
                loop {
                    match ws.poll_read() {
                        Ok(Some(frame)) => {
                            did_io = true;
                            let (failed, settled_rpcs, settled_joins, new_inbound) = {
                                let mut guard =
                                    handle.state.lock().unwrap_or_else(|e| e.into_inner());
                                let before = guard.inbound.len();
                                let (f, s, j) = guard.on_raw_frame(
                                    SocketId::Direct(conn_id),
                                    &frame,
                                    Instant::now(),
                                    now_ms(),
                                );
                                (f, s, j, guard.inbound.len() > before)
                            };
                            for (r, m) in failed {
                                r.resolve(Err(m));
                            }
                            for (r, res) in settled_rpcs {
                                r.resolve(res);
                            }
                            for (r, res) in settled_joins {
                                r.resolve(res);
                            }
                            if new_inbound {
                                handle.signal_pump();
                            }
                        }
                        Ok(None) => break,
                        Err(reason) => {
                            closed_sockets.push((SocketId::Direct(conn_id), reason));
                            break;
                        }
                    }
                }
            }
        }

        for (sock, reason) in closed_sockets {
            match sock {
                SocketId::Relay => {
                    relay_ws = None;
                }
                SocketId::Direct(cid) => {
                    direct_ws.remove(&cid);
                }
            }
            let (rpcs, joins) = {
                let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.on_socket_closed(sock, &reason, Instant::now())
            };
            for (r, m) in rpcs {
                r.resolve(Err(m));
            }
            for (r, m) in joins {
                r.resolve(Err(m));
            }
            handle.signal_pump();
        }

        let has_queued_actions = {
            let guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
            !guard.actions.is_empty()
        };
        if did_io || has_queued_actions {
            continue;
        }

        // Wait briefly when sockets are active, or park longer when suspended.
        let wait_dur = if !foreground || (relay_ws.is_none() && direct_ws.is_empty()) {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(15)
        };
        let (lock, cvar) = &*handle.wake;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !*guard {
            let (mut g, _) = cvar
                .wait_timeout(guard, wait_dur)
                .unwrap_or_else(|e| e.into_inner());
            *g = false;
        } else {
            let mut g = guard;
            *g = false;
        }
    }
}

// ----------------------------------------------------------------------------
// Self-Hosted Zero-Trust Blind Relay (`spawn_local_relay_server`)
// ----------------------------------------------------------------------------

#[cfg(not(target_family = "wasm"))]
type RelayRoutingTable = Arc<Mutex<BTreeMap<DeviceId, (u64, mpsc::Sender<Vec<u8>>)>>>;

/// Handle to a running zero-trust blind WebSocket relay server. Stopping or
/// dropping this handle cleanly terminates the acceptor and client loops.
#[cfg(not(target_family = "wasm"))]
pub struct LocalRelayServer {
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    acceptor: Option<thread::JoinHandle<()>>,
}

#[cfg(not(target_family = "wasm"))]
impl LocalRelayServer {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}", self.local_addr)
    }

    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.acceptor.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for LocalRelayServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawns a self-hosted zero-trust blind WebSocket relay on `bind_addr`.
/// Clients authenticate ownership of their `DeviceId` via `RelayHello` ->
/// `RelayChallenge` -> `RelayAuth` (Ed25519); the relay forwards opaque
/// encrypted frames without ever possessing session keys or plaintext.
#[cfg(not(target_family = "wasm"))]
pub fn spawn_local_relay_server(bind_addr: impl ToSocketAddrs) -> Result<LocalRelayServer> {
    let listener = TcpListener::bind(bind_addr).context("Failed to bind local relay server")?;
    let local_addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = Arc::clone(&shutdown);
    let routes: RelayRoutingTable = Arc::new(Mutex::new(BTreeMap::new()));
    let next_client_nonce = Arc::new(AtomicU64::new(1));

    let acceptor = thread::Builder::new()
        .name("dl-blind-relay".into())
        .spawn(move || {
            while !shutdown_loop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let client_shutdown = Arc::clone(&shutdown_loop);
                        let client_routes = Arc::clone(&routes);
                        let conn_nonce = next_client_nonce.fetch_add(1, Ordering::Relaxed);
                        let _ = thread::spawn(move || {
                            run_blind_relay_client(
                                stream,
                                conn_nonce,
                                client_routes,
                                client_shutdown,
                            );
                        });
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        })?;

    Ok(LocalRelayServer {
        local_addr,
        shutdown,
        acceptor: Some(acceptor),
    })
}

#[cfg(not(target_family = "wasm"))]
fn run_blind_relay_client(
    stream: TcpStream,
    conn_nonce: u64,
    routes: RelayRoutingTable,
    shutdown: Arc<AtomicBool>,
) {
    let Ok(mut ws) = NativeWs::accept_nonblocking(stream) else {
        return;
    };

    // Phase 1: Ed25519 challenge-response authentication (`RelayHello` -> `RelayChallenge` -> `RelayAuth`).
    let auth_deadline = Instant::now() + Duration::from_secs(10);
    let mut pending_hello: Option<(RelayHello, RelayChallenge)> = None;
    let mut authed_device: Option<DeviceId> = None;

    while !shutdown.load(Ordering::Acquire) && Instant::now() < auth_deadline {
        match ws.poll_read() {
            Ok(Some(bytes)) => {
                let Ok(frame) = decode_relay_frame(&bytes) else {
                    ws.close_gracefully();
                    return;
                };
                match frame {
                    RelayControlFrame::Hello(hello) if pending_hello.is_none() => {
                        if let Err(err) = hello.validate() {
                            if let Ok(out) = encode_relay_frame(&RelayControlFrame::AuthError {
                                message: format!("{err:#}"),
                            }) {
                                let _ = ws.send_binary(out);
                            }
                            ws.close_gracefully();
                            return;
                        }
                        let Ok(challenge) = RelayChallenge::generate(now_ms()) else {
                            ws.close_gracefully();
                            return;
                        };
                        if let Ok(out) =
                            encode_relay_frame(&RelayControlFrame::Challenge(challenge.clone()))
                            && ws.send_binary(out).is_ok()
                        {
                            pending_hello = Some((hello, challenge));
                        } else {
                            return;
                        }
                    }
                    RelayControlFrame::Auth(auth) => {
                        let Some((hello, challenge)) = &pending_hello else {
                            ws.close_gracefully();
                            return;
                        };
                        if let Err(err) = auth.verify(hello, challenge) {
                            if let Ok(out) = encode_relay_frame(&RelayControlFrame::AuthError {
                                message: format!("{err:#}"),
                            }) {
                                let _ = ws.send_binary(out);
                            }
                            ws.close_gracefully();
                            return;
                        }
                        authed_device = Some(hello.device_id.clone());
                        break;
                    }
                    _ => {
                        ws.close_gracefully();
                        return;
                    }
                }
            }
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return,
        }
    }

    let Some(device_id) = authed_device else {
        ws.close_gracefully();
        return;
    };

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    {
        let mut table = routes.lock().unwrap_or_else(|e| e.into_inner());
        table.insert(device_id.clone(), (conn_nonce, tx));
    }

    if let Ok(ok_bytes) = encode_relay_frame(&RelayControlFrame::AuthOk {
        device_id: device_id.clone(),
    }) && ws.send_binary(ok_bytes).is_err()
    {
        evict_relay_route(&routes, &device_id, conn_nonce);
        return;
    }

    // Phase 2: Blind forwarding loop.
    let mut last_activity = Instant::now();
    while !shutdown.load(Ordering::Acquire) {
        let mut did_work = false;
        while let Ok(outbound) = rx.try_recv() {
            did_work = true;
            if ws.send_binary(outbound).is_err() {
                evict_relay_route(&routes, &device_id, conn_nonce);
                return;
            }
        }

        match ws.poll_read() {
            Ok(Some(raw)) => {
                did_work = true;
                last_activity = Instant::now();
                if let Ok(RelayControlFrame::Forward {
                    from,
                    to,
                    channel_id,
                    payload,
                }) = decode_relay_frame(&raw)
                {
                    if from != device_id || to == device_id || payload.len() > MAX_RELAY_FRAME_BYTES
                    {
                        continue;
                    }
                    let forwarded = encode_relay_frame(&RelayControlFrame::Forward {
                        from: device_id.clone(),
                        to: to.clone(),
                        channel_id,
                        payload,
                    });
                    let Ok(fwd_bytes) = forwarded else {
                        continue;
                    };
                    let delivered = {
                        let table = routes.lock().unwrap_or_else(|e| e.into_inner());
                        table
                            .get(&to)
                            .is_some_and(|(_, peer_tx)| peer_tx.send(fwd_bytes).is_ok())
                    };
                    if !delivered
                        && let Ok(unreach) =
                            encode_relay_frame(&RelayControlFrame::PeerUnreachable {
                                peer: to,
                                channel_id,
                            })
                        && ws.send_binary(unreach).is_err()
                    {
                        break;
                    }
                }
            }
            Ok(None) => {}
            Err(_) => break,
        }

        if Instant::now().saturating_duration_since(last_activity) > Duration::from_secs(60) {
            break;
        }
        if !did_work {
            thread::sleep(Duration::from_millis(10));
        }
    }

    ws.close_gracefully();
    evict_relay_route(&routes, &device_id, conn_nonce);
}

#[cfg(not(target_family = "wasm"))]
fn evict_relay_route(routes: &RelayRoutingTable, device_id: &DeviceId, conn_nonce: u64) {
    let mut table = routes.lock().unwrap_or_else(|e| e.into_inner());
    if table.get(device_id).is_some_and(|(n, _)| *n == conn_nonce) {
        table.remove(device_id);
    }
}

// ============================================================================
// Web (`wasm32-unknown-unknown`) Driver (`web_sys::WebSocket` + `spawn_local`)
// ============================================================================

#[cfg(target_family = "wasm")]
struct WasmSocketSlot {
    ws: web_sys::WebSocket,
    _onopen: Closure<dyn FnMut(web_sys::Event)>,
    _onmessage: Closure<dyn FnMut(web_sys::MessageEvent)>,
    _onerror: Closure<dyn FnMut(web_sys::Event)>,
    _onclose: Closure<dyn FnMut(web_sys::CloseEvent)>,
}

#[cfg(target_family = "wasm")]
impl Drop for WasmSocketSlot {
    fn drop(&mut self) {
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onerror(None);
        self.ws.set_onclose(None);
        let _ = self.ws.close();
    }
}

#[cfg(target_family = "wasm")]
enum WasmWsEvent {
    Opened {
        socket: SocketId,
        target_peer: Option<DeviceId>,
    },
    Message {
        socket: SocketId,
        bytes: Vec<u8>,
    },
    Closed {
        socket: SocketId,
        reason: String,
    },
}

#[cfg(target_family = "wasm")]
async fn wasm_sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let global = js_sys::global();
        if let Ok(set_timeout) = js_sys::Reflect::get(&global, &JsValue::from_str("setTimeout"))
            && let Ok(func) = set_timeout.dyn_into::<js_sys::Function>()
        {
            let _ = func.call2(&global, &resolve, &JsValue::from_f64(f64::from(ms)));
        } else {
            let _ = resolve.call0(&JsValue::NULL);
        }
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

#[cfg(target_family = "wasm")]
fn open_wasm_socket(
    url: &str,
    socket: SocketId,
    target_peer: Option<DeviceId>,
    events: &Arc<Mutex<VecDeque<WasmWsEvent>>>,
) -> Result<WasmSocketSlot> {
    let ws = web_sys::WebSocket::new(url)
        .map_err(|e| anyhow::anyhow!("web_sys::WebSocket::new failed: {e:?}"))?;
    ws.set_binary_type(web_sys::BinaryType::Arraybuffer);

    let ev_open = Arc::clone(events);
    let peer_open = target_peer.clone();
    let onopen = Closure::wrap(Box::new(move |_: web_sys::Event| {
        let mut q = ev_open.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(WasmWsEvent::Opened {
            socket,
            target_peer: peer_open.clone(),
        });
    }) as Box<dyn FnMut(web_sys::Event)>);
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));

    let ev_msg = Arc::clone(events);
    let onmessage = Closure::wrap(Box::new(move |event: web_sys::MessageEvent| {
        let data = event.data();
        let maybe_bytes = if let Ok(abuf) = data.clone().dyn_into::<js_sys::ArrayBuffer>() {
            Some(js_sys::Uint8Array::new(&abuf).to_vec())
        } else {
            data.as_string().map(String::into_bytes)
        };
        if let Some(bytes) = maybe_bytes {
            let mut q = ev_msg.lock().unwrap_or_else(|e| e.into_inner());
            q.push_back(WasmWsEvent::Message { socket, bytes });
        }
    }) as Box<dyn FnMut(web_sys::MessageEvent)>);
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));

    let ev_err = Arc::clone(events);
    let onerror = Closure::wrap(Box::new(move |_: web_sys::Event| {
        let mut q = ev_err.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(WasmWsEvent::Closed {
            socket,
            reason: "Browser WebSocket error".into(),
        });
    }) as Box<dyn FnMut(web_sys::Event)>);
    ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));

    let ev_close = Arc::clone(events);
    let onclose = Closure::wrap(Box::new(move |event: web_sys::CloseEvent| {
        let mut q = ev_close.lock().unwrap_or_else(|e| e.into_inner());
        let reason = event.reason();
        q.push_back(WasmWsEvent::Closed {
            socket,
            reason: if reason.is_empty() {
                format!("WebSocket closed (code {})", event.code())
            } else {
                reason
            },
        });
    }) as Box<dyn FnMut(web_sys::CloseEvent)>);
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));

    Ok(WasmSocketSlot {
        ws,
        _onopen: onopen,
        _onmessage: onmessage,
        _onerror: onerror,
        _onclose: onclose,
    })
}

#[cfg(target_family = "wasm")]
impl PeerTransportHandle {
    fn ensure_wasm_worker(&self) {
        if self
            .wasm_loop_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let handle = self.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let events: Arc<Mutex<VecDeque<WasmWsEvent>>> = Arc::new(Mutex::new(VecDeque::new()));
            let mut relay_ws: Option<WasmSocketSlot> = None;
            let mut direct_ws: BTreeMap<u64, WasmSocketSlot> = BTreeMap::new();

            loop {
                // 1. Drain inbound browser WebSocket callback events.
                let drained_events: Vec<WasmWsEvent> = {
                    let mut q = events.lock().unwrap_or_else(|e| e.into_inner());
                    q.drain(..).collect()
                };
                for ev in drained_events {
                    match ev {
                        WasmWsEvent::Opened {
                            socket,
                            target_peer,
                        } => {
                            let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                            guard.on_socket_opened(socket, target_peer, Instant::now());
                        }
                        WasmWsEvent::Message { socket, bytes } => {
                            let (failed, settled_rpcs, settled_joins, new_inbound) = {
                                let mut guard =
                                    handle.state.lock().unwrap_or_else(|e| e.into_inner());
                                let before = guard.inbound.len();
                                let (f, s, j) =
                                    guard.on_raw_frame(socket, &bytes, Instant::now(), now_ms());
                                (f, s, j, guard.inbound.len() > before)
                            };
                            for (r, m) in failed {
                                r.resolve(Err(m));
                            }
                            for (r, res) in settled_rpcs {
                                r.resolve(res);
                            }
                            for (r, res) in settled_joins {
                                r.resolve(res);
                            }
                            if new_inbound {
                                handle.signal_pump();
                            }
                        }
                        WasmWsEvent::Closed { socket, reason } => {
                            match socket {
                                SocketId::Relay => {
                                    relay_ws = None;
                                }
                                SocketId::Direct(cid) => {
                                    direct_ws.remove(&cid);
                                }
                            }
                            let (rpcs, joins) = {
                                let mut guard =
                                    handle.state.lock().unwrap_or_else(|e| e.into_inner());
                                guard.on_socket_closed(socket, &reason, Instant::now())
                            };
                            for (r, m) in rpcs {
                                r.resolve(Err(m));
                            }
                            for (r, m) in joins {
                                r.resolve(Err(m));
                            }
                            handle.signal_pump();
                        }
                    }
                }

                // 2. Step protocol timers & drain driver actions.
                let (is_shutdown, actions, timer_rpcs, timer_joins, had_inbound) = {
                    let mut guard = handle.state.lock().unwrap_or_else(|e| e.into_inner());
                    let (tr, tj) = guard.step_timers(Instant::now(), now_ms());
                    let acts: Vec<DriverAction> = guard.actions.drain(..).collect();
                    (guard.shutdown, acts, tr, tj, !guard.inbound.is_empty())
                };

                for (r, m) in timer_rpcs {
                    r.resolve(Err(m));
                }
                for (r, m) in timer_joins {
                    r.resolve(Err(m));
                }
                if had_inbound {
                    handle.signal_pump();
                }

                if is_shutdown {
                    drop(relay_ws);
                    direct_ws.clear();
                    handle.wasm_loop_running.store(false, Ordering::Release);
                    break;
                }

                // 3. Execute browser WebSocket actions.
                for action in actions {
                    match action {
                        DriverAction::OpenRelay { url } => {
                            relay_ws = None;
                            match open_wasm_socket(&url, SocketId::Relay, None, &events) {
                                Ok(slot) => relay_ws = Some(slot),
                                Err(err) => {
                                    let mut q = events.lock().unwrap_or_else(|e| e.into_inner());
                                    q.push_back(WasmWsEvent::Closed {
                                        socket: SocketId::Relay,
                                        reason: format!("{err:#}"),
                                    });
                                }
                            }
                        }
                        DriverAction::CloseRelay => {
                            relay_ws = None;
                        }
                        DriverAction::OpenDirect {
                            conn_id,
                            url,
                            target_peer,
                        } => {
                            direct_ws.remove(&conn_id);
                            match open_wasm_socket(
                                &url,
                                SocketId::Direct(conn_id),
                                Some(target_peer),
                                &events,
                            ) {
                                Ok(slot) => {
                                    direct_ws.insert(conn_id, slot);
                                }
                                Err(err) => {
                                    let mut q = events.lock().unwrap_or_else(|e| e.into_inner());
                                    q.push_back(WasmWsEvent::Closed {
                                        socket: SocketId::Direct(conn_id),
                                        reason: format!("{err:#}"),
                                    });
                                }
                            }
                        }
                        DriverAction::CloseDirect { conn_id } => {
                            direct_ws.remove(&conn_id);
                        }
                        DriverAction::SendRaw { socket, bytes } => {
                            let target = match socket {
                                SocketId::Relay => relay_ws.as_ref(),
                                SocketId::Direct(cid) => direct_ws.get(&cid),
                            };
                            if let Some(slot) = target
                                && slot.ws.ready_state() == web_sys::WebSocket::OPEN
                                && slot.ws.send_with_u8_array(&bytes).is_err()
                            {
                                let mut q = events.lock().unwrap_or_else(|e| e.into_inner());
                                q.push_back(WasmWsEvent::Closed {
                                    socket,
                                    reason: "WebSocket binary send failed".into(),
                                });
                            }
                        }
                    }
                }

                let has_immediate_work = {
                    let q_nonempty = !events.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
                    let acts_nonempty = !handle
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .actions
                        .is_empty();
                    q_nonempty || acts_nonempty
                };
                if has_immediate_work {
                    wasm_sleep_ms(0).await;
                } else {
                    wasm_sleep_ms(50).await;
                }
            }
        });
    }
}

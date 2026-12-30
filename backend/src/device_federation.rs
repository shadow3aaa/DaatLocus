//! One-shot translation of `DL.Runtime.DeviceFederation` and
//! `DL.Runtime.CrossDeviceFork`, together with SQLite device metadata
//! persistence (`DeviceSecretStore`) and mutual E2EE handshake / AEAD
//! session cryptography.

use crate::{
    Actor, Body, Destination, InheritedTurn, Job, Project, ProjectId, Request, Session,
    SessionBinding, SessionStatus, TerminalOutput, TerminalOutputPage, TerminalStatus, TraceCall,
    TraceStep,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(not(target_family = "wasm"))]
use std::time::{SystemTime, UNIX_EPOCH};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use url::Url;
#[cfg(target_family = "wasm")]
use web_time::{SystemTime, UNIX_EPOCH};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519Secret};

type HmacSha256 = Hmac<Sha256>;

/// `DL.Runtime.CrossDeviceFork.formatVersion`
pub const FORMAT_VERSION: u64 = 1;

/// Wire protocol version for relay auth, pairing invites, and 2-RTT E2EE handshakes.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default lifetime (10 minutes) for a `dl-pair://v1` single-use invite.
pub const DEFAULT_PAIRING_TTL_MS: u64 = 10 * 60 * 1_000;

/// SQLite DDL for device identity metadata, relay/direct network settings, and
/// pinned paired devices. Private Ed25519 signing seeds live in `DeviceSecretStore`,
/// never in SQLite tables.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS device_identity (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    device_id TEXT NOT NULL CHECK (length(device_id) = 64),
    display_name TEXT NOT NULL,
    platform TEXT NOT NULL,
    verifying_key BLOB NOT NULL CHECK (length(verifying_key) = 32),
    created_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS device_network_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    relay_url TEXT,
    direct_listen_addr TEXT,
    advertise_direct_url TEXT,
    auto_connect INTEGER NOT NULL DEFAULT 1 CHECK (auto_connect IN (0, 1))
);
CREATE TABLE IF NOT EXISTS paired_devices (
    device_id TEXT PRIMARY KEY CHECK (length(device_id) = 64),
    display_name TEXT NOT NULL,
    platform TEXT NOT NULL,
    verifying_key BLOB NOT NULL CHECK (length(verifying_key) = 32),
    direct_ws_url TEXT,
    relay_url TEXT,
    paired_at_ms INTEGER NOT NULL,
    last_seen_ms INTEGER
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS browser_relay_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    custom_url TEXT
);";

/// Wall-clock timestamp in milliseconds since Unix epoch (Native + WASM compatible).
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub(crate) fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0u8; N];
    getrandom::fill(&mut out)
        .map_err(|_| anyhow::anyhow!("Cryptographic randomness is unavailable"))?;
    Ok(out)
}

fn sha256_concat(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> Result<[u8; 32]> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key)
        .map_err(|_| anyhow::anyhow!("Invalid HMAC key length"))?;
    for part in parts {
        mac.update(part);
    }
    Ok(mac.finalize().into_bytes().into())
}

fn verify_hmac_sha256(key: &[u8], parts: &[&[u8]], expected_tag: &[u8; 32]) -> Result<()> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key)
        .map_err(|_| anyhow::anyhow!("Invalid HMAC key length"))?;
    for part in parts {
        mac.update(part);
    }
    mac.verify_slice(expected_tag)
        .map_err(|_| anyhow::anyhow!("Cryptographic MAC verification failed"))
}

fn hkdf_expand<const N: usize>(salt: &[u8], ikm: &[u8], info: &[u8]) -> Result<[u8; N]> {
    let hk = Hkdf::<Sha256>::new(Some(salt), ikm);
    let mut okm = [0u8; N];
    hk.expand(info, &mut okm)
        .map_err(|_| anyhow::anyhow!("HKDF key derivation failed"))?;
    Ok(okm)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_b64_exact<const N: usize>(encoded: &str, label: &str) -> Result<[u8; N]> {
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .with_context(|| format!("Invalid base64url encoding for {label}"))?;
    let arr: [u8; N] = raw
        .try_into()
        .map_err(|_| anyhow::anyhow!("Invalid byte length for {label}: expected {N} bytes"))?;
    Ok(arr)
}

fn encode_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn validate_ws_url(raw: &str, label: &str) -> Result<()> {
    let parsed = Url::parse(raw).with_context(|| format!("Invalid {label} URL"))?;
    ensure!(
        matches!(parsed.scheme(), "ws" | "wss"),
        "{label} URL must use ws:// or wss://"
    );
    ensure!(
        parsed.host_str().is_some_and(|h| !h.is_empty()),
        "{label} URL must include a host"
    );
    Ok(())
}

// ============================================================================
// Serde adapters for fixed byte arrays, Vec<u8>, BTreeMap<Request, _>,
// TraceStep, TerminalOutput, and TerminalOutputPage.
// ============================================================================

pub(crate) mod serde_b64_16 {
    use super::*;
    pub fn serialize<S: Serializer>(bytes: &[u8; 16], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 16], D::Error> {
        let encoded = String::deserialize(d)?;
        decode_b64_exact::<16>(&encoded, "16-byte field").map_err(serde::de::Error::custom)
    }
}

pub(crate) mod serde_b64_32 {
    use super::*;
    pub fn serialize<S: Serializer>(bytes: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let encoded = String::deserialize(d)?;
        decode_b64_exact::<32>(&encoded, "32-byte field").map_err(serde::de::Error::custom)
    }
}

pub(crate) mod serde_b64_64 {
    use super::*;
    pub fn serialize<S: Serializer>(bytes: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        let encoded = String::deserialize(d)?;
        decode_b64_exact::<64>(&encoded, "64-byte signature").map_err(serde::de::Error::custom)
    }
}

pub(crate) mod serde_b64_vec {
    use super::*;
    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(d)?;
        URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(serde::de::Error::custom)
    }
}

pub(crate) mod serde_request_map {
    use super::*;
    pub fn serialize<V, S>(map: &BTreeMap<Request, V>, s: S) -> Result<S::Ok, S::Error>
    where
        V: Serialize,
        S: Serializer,
    {
        let entries: Vec<(&Request, &V)> = map.iter().collect();
        entries.serialize(s)
    }

    pub fn deserialize<'de, V, D>(d: D) -> Result<BTreeMap<Request, V>, D::Error>
    where
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let entries = Vec::<(Request, V)>::deserialize(d)?;
        Ok(entries.into_iter().collect())
    }
}

#[derive(Serialize, Deserialize)]
struct WireTraceCall {
    alias: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call_id: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    arguments: Value,
    #[serde(default)]
    result: Option<Value>,
    error: bool,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    stages: Vec<WireTraceCall>,
}

impl From<&TraceCall> for WireTraceCall {
    fn from(c: &TraceCall) -> Self {
        Self {
            alias: c.alias.clone(),
            call_id: c.call_id.clone(),
            tool: c.tool.clone(),
            arguments: c.arguments.clone(),
            result: c.result.clone(),
            error: c.error,
            duration_ms: c.duration_ms,
            stages: c.stages.iter().map(Self::from).collect(),
        }
    }
}

impl From<WireTraceCall> for TraceCall {
    fn from(c: WireTraceCall) -> Self {
        Self {
            alias: c.alias,
            call_id: c.call_id,
            tool: c.tool,
            arguments: c.arguments,
            result: c.result,
            error: c.error,
            duration_ms: c.duration_ms,
            stages: c.stages.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireTraceStep {
    thinking: String,
    thinking_ms: u64,
    started_ms: u64,
    ended_ms: u64,
    call: Option<WireTraceCall>,
}

impl From<&TraceStep> for WireTraceStep {
    fn from(step: &TraceStep) -> Self {
        Self {
            thinking: step.thinking.clone(),
            thinking_ms: step.thinking_ms,
            started_ms: step.started_ms,
            ended_ms: step.ended_ms,
            call: step.call.as_ref().map(WireTraceCall::from),
        }
    }
}

impl From<WireTraceStep> for TraceStep {
    fn from(step: WireTraceStep) -> Self {
        Self {
            thinking: step.thinking,
            thinking_ms: step.thinking_ms,
            started_ms: step.started_ms,
            ended_ms: step.ended_ms,
            call: step.call.map(Into::into),
        }
    }
}

pub(crate) mod serde_trace_map {
    use super::*;
    pub fn serialize<S: Serializer>(
        map: &BTreeMap<Request, Vec<TraceStep>>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        let entries: Vec<(&Request, Vec<WireTraceStep>)> = map
            .iter()
            .map(|(req, steps)| (req, steps.iter().map(WireTraceStep::from).collect()))
            .collect();
        entries.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<Request, Vec<TraceStep>>, D::Error> {
        let entries = Vec::<(Request, Vec<WireTraceStep>)>::deserialize(d)?;
        Ok(entries
            .into_iter()
            .map(|(req, steps)| (req, steps.into_iter().map(Into::into).collect()))
            .collect())
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireTerminalStatus {
    Starting,
    Running,
    Draining,
    Exited,
    Failed,
}

impl From<TerminalStatus> for WireTerminalStatus {
    fn from(status: TerminalStatus) -> Self {
        match status {
            TerminalStatus::Starting => Self::Starting,
            TerminalStatus::Running => Self::Running,
            TerminalStatus::Draining => Self::Draining,
            TerminalStatus::Exited => Self::Exited,
            TerminalStatus::Failed => Self::Failed,
        }
    }
}

impl From<WireTerminalStatus> for TerminalStatus {
    fn from(status: WireTerminalStatus) -> Self {
        match status {
            WireTerminalStatus::Starting => Self::Starting,
            WireTerminalStatus::Running => Self::Running,
            WireTerminalStatus::Draining => Self::Draining,
            WireTerminalStatus::Exited => Self::Exited,
            WireTerminalStatus::Failed => Self::Failed,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireTerminalOutput {
    generation: u64,
    serial: u64,
    status: WireTerminalStatus,
    exit_code: Option<i32>,
    signal: Option<i32>,
    output: String,
    omitted_bytes: u64,
    output_incomplete: bool,
    error: Option<String>,
}

impl From<&TerminalOutput> for WireTerminalOutput {
    fn from(o: &TerminalOutput) -> Self {
        Self {
            generation: o.generation,
            serial: o.serial,
            status: o.status.into(),
            exit_code: o.exit_code,
            signal: o.signal,
            output: o.output.clone(),
            omitted_bytes: o.omitted_bytes,
            output_incomplete: o.output_incomplete,
            error: o.error.clone(),
        }
    }
}

impl From<WireTerminalOutput> for TerminalOutput {
    fn from(o: WireTerminalOutput) -> Self {
        Self {
            generation: o.generation,
            serial: o.serial,
            status: o.status.into(),
            exit_code: o.exit_code,
            signal: o.signal,
            output: o.output,
            omitted_bytes: o.omitted_bytes,
            output_incomplete: o.output_incomplete,
            error: o.error,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WireTerminalOutputPage {
    output_id: String,
    output: String,
    output_cursor: u64,
    next_output_cursor: u64,
    output_bytes: u64,
    has_more_output: bool,
    state: WireTerminalStatus,
    exit_code: Option<i32>,
    signal: Option<i32>,
    output_incomplete: bool,
    missing_output_bytes: u64,
    output_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl From<&TerminalOutputPage> for WireTerminalOutputPage {
    fn from(p: &TerminalOutputPage) -> Self {
        Self {
            output_id: p.output_id.clone(),
            output: p.output.clone(),
            output_cursor: p.output_cursor,
            next_output_cursor: p.next_output_cursor,
            output_bytes: p.output_bytes,
            has_more_output: p.has_more_output,
            state: p.state.into(),
            exit_code: p.exit_code,
            signal: p.signal,
            output_incomplete: p.output_incomplete,
            missing_output_bytes: p.missing_output_bytes,
            output_error: p.output_error.clone(),
            error: p.error.clone(),
        }
    }
}

impl From<WireTerminalOutputPage> for TerminalOutputPage {
    fn from(p: WireTerminalOutputPage) -> Self {
        Self {
            output_id: p.output_id,
            output: p.output,
            output_cursor: p.output_cursor,
            next_output_cursor: p.next_output_cursor,
            output_bytes: p.output_bytes,
            has_more_output: p.has_more_output,
            state: p.state.into(),
            exit_code: p.exit_code,
            signal: p.signal,
            output_incomplete: p.output_incomplete,
            missing_output_bytes: p.missing_output_bytes,
            output_error: p.output_error,
            error: p.error,
        }
    }
}

pub(crate) mod serde_terminal_outputs {
    use super::*;
    pub fn serialize<S: Serializer>(outputs: &[TerminalOutput], s: S) -> Result<S::Ok, S::Error> {
        let wire: Vec<WireTerminalOutput> = outputs.iter().map(WireTerminalOutput::from).collect();
        wire.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<TerminalOutput>, D::Error> {
        let wire = Vec::<WireTerminalOutput>::deserialize(d)?;
        Ok(wire.into_iter().map(Into::into).collect())
    }
}

pub(crate) mod serde_terminal_page {
    use super::*;
    pub fn serialize<S: Serializer>(page: &TerminalOutputPage, s: S) -> Result<S::Ok, S::Error> {
        WireTerminalOutputPage::from(page).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<TerminalOutputPage, D::Error> {
        Ok(WireTerminalOutputPage::deserialize(d)?.into())
    }
}

// ============================================================================
// Device Identity, Pairing Invites, and Multi-Device Session References
// ============================================================================

/// 64-character lowercase hexadecimal SHA-256 digest of a device's 32-byte
/// Ed25519 verifying key (`DL.Runtime.DeviceFederation.DeviceId`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceId(pub String);

/// `DL.Runtime.DeviceFederation.validDeviceId`: exactly 64 lowercase hex digits.
pub fn valid_device_id(id: &DeviceId) -> bool {
    id.0.len() == 64 && id.0.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `DL.Runtime.DeviceFederation.shortBadge`: 8-character prefix badge for UI chrome.
pub fn short_badge(id: &DeviceId) -> String {
    id.0.chars().take(8).collect()
}

impl DeviceId {
    pub fn from_verifying_key_bytes(verifying_key: &[u8; 32]) -> Self {
        let digest: [u8; 32] = Sha256::digest(verifying_key).into();
        Self(hex_lower(&digest))
    }

    pub fn is_valid(&self) -> bool {
        valid_device_id(self)
    }

    pub fn short_badge(&self) -> String {
        short_badge(self)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for DeviceId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Local device identity bound to an Ed25519 keypair. The private 32-byte signing
/// seed is redacted from `Debug` output and persisted only through `DeviceSecretStore`.
#[derive(Clone)]
pub struct DeviceIdentity {
    pub device_id: DeviceId,
    pub display_name: String,
    pub platform: String,
    pub verifying_key: [u8; 32],
    signing_seed: [u8; 32],
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id)
            .field("display_name", &self.display_name)
            .field("platform", &self.platform)
            .field("verifying_key", &URL_SAFE_NO_PAD.encode(self.verifying_key))
            .finish_non_exhaustive()
    }
}

impl PartialEq for DeviceIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.device_id == other.device_id
            && self.display_name == other.display_name
            && self.platform == other.platform
            && self.verifying_key == other.verifying_key
    }
}

impl Eq for DeviceIdentity {}

impl DeviceIdentity {
    pub fn default_platform() -> &'static str {
        if cfg!(target_family = "wasm") {
            "web"
        } else {
            std::env::consts::OS
        }
    }

    pub fn generate(display_name: impl Into<String>, platform: impl Into<String>) -> Result<Self> {
        let seed = random_bytes::<32>()?;
        Ok(Self::from_secret_seed(seed, display_name, platform))
    }

    pub fn from_secret_seed(
        signing_seed: [u8; 32],
        display_name: impl Into<String>,
        platform: impl Into<String>,
    ) -> Self {
        let signing_key = SigningKey::from_bytes(&signing_seed);
        let verifying_key = signing_key.verifying_key().to_bytes();
        let device_id = DeviceId::from_verifying_key_bytes(&verifying_key);
        let name = display_name.into();
        let normalized_name = if name.trim().is_empty() {
            format!("Device {}", device_id.short_badge())
        } else {
            name.trim().to_owned()
        };
        let plat = platform.into();
        let normalized_platform = if plat.trim().is_empty() {
            Self::default_platform().to_owned()
        } else {
            plat.trim().to_owned()
        };
        Self {
            device_id,
            display_name: normalized_name,
            platform: normalized_platform,
            verifying_key,
            signing_seed,
        }
    }

    pub fn secret_seed(&self) -> &[u8; 32] {
        &self.signing_seed
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        let signing_key = SigningKey::from_bytes(&self.signing_seed);
        signing_key.sign(message).to_bytes()
    }

    pub fn verify_signature(
        verifying_key: &[u8; 32],
        expected_id: &DeviceId,
        message: &[u8],
        signature: &[u8; 64],
    ) -> Result<()> {
        ensure!(
            valid_device_id(expected_id),
            "Device ID is not a valid 64-hex SHA-256 digest"
        );
        let derived = DeviceId::from_verifying_key_bytes(verifying_key);
        ensure!(
            &derived == expected_id,
            "Ed25519 verifying key does not match claimed DeviceId"
        );
        let vk = VerifyingKey::from_bytes(verifying_key)
            .map_err(|_| anyhow::anyhow!("Invalid Ed25519 verifying key"))?;
        let sig = Signature::from_bytes(signature);
        vk.verify_strict(message, &sig)
            .or_else(|_| vk.verify(message, &sig))
            .map_err(|_| anyhow::anyhow!("Ed25519 signature verification failed"))
    }
}

/// `DL.Runtime.DeviceFederation.Reachability`: monotonic epoch fencing for
/// connected remote replicas.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Reachability {
    #[default]
    Offline,
    Connecting,
    Online {
        epoch: u64,
    },
}

impl Reachability {
    pub fn is_online(self) -> bool {
        matches!(self, Self::Online { .. })
    }

    pub fn online_epoch(self) -> Option<u64> {
        match self {
            Self::Online { epoch } => Some(epoch),
            Self::Offline | Self::Connecting => None,
        }
    }
}

/// Durable record of a paired peer device with its pinned Ed25519 verifying key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDevice {
    pub device_id: DeviceId,
    pub display_name: String,
    pub platform: String,
    #[serde(with = "serde_b64_32")]
    pub verifying_key: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_ws_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    pub paired_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_ms: Option<u64>,
}

impl PairedDevice {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_device_id(&self.device_id),
            "Paired device ID is invalid"
        );
        ensure!(
            !self.display_name.trim().is_empty(),
            "Paired device display name must not be empty"
        );
        ensure!(
            !self.platform.trim().is_empty(),
            "Paired device platform must not be empty"
        );
        ensure!(
            DeviceId::from_verifying_key_bytes(&self.verifying_key) == self.device_id,
            "Paired device verifying key does not match its DeviceId"
        );
        VerifyingKey::from_bytes(&self.verifying_key)
            .map_err(|_| anyhow::anyhow!("Paired device verifying key is malformed"))?;
        if let Some(direct) = &self.direct_ws_url {
            validate_ws_url(direct, "direct peer")?;
        }
        if let Some(relay) = &self.relay_url {
            validate_ws_url(relay, "relay")?;
        }
        Ok(())
    }

    pub fn is_valid(&self) -> bool {
        self.validate().is_ok()
    }
}

/// Network configuration for cross-device WebSocket relay and optional direct listening.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_listen_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise_direct_url: Option<String>,
    pub auto_connect: bool,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            relay_url: None,
            direct_listen_addr: None,
            advertise_direct_url: None,
            auto_connect: true,
        }
    }
}

impl RelayConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(url) = &self.relay_url {
            validate_ws_url(url, "relay")?;
        }
        if let Some(url) = &self.advertise_direct_url {
            validate_ws_url(url, "advertised direct")?;
        }
        if let Some(addr) = &self.direct_listen_addr {
            ensure!(
                !addr.trim().is_empty(),
                "Direct listen address must not be empty"
            );
        }
        Ok(())
    }
}

/// Single-use `dl-pair://v1?...` invite binding the inviter's Ed25519 identity,
/// transport endpoints, expiry deadline, and a 256-bit high-entropy PSK.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingInvite {
    pub version: u32,
    pub inviter_id: DeviceId,
    pub inviter_name: String,
    pub inviter_platform: String,
    #[serde(with = "serde_b64_32")]
    pub inviter_verifying_key: [u8; 32],
    #[serde(with = "serde_b64_32")]
    pub psk: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_ws_url: Option<String>,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    #[serde(with = "serde_b64_64")]
    pub signature: [u8; 64],
}

impl PairingInvite {
    fn signing_transcript(
        version: u32,
        inviter_id: &DeviceId,
        inviter_name: &str,
        inviter_platform: &str,
        inviter_verifying_key: &[u8; 32],
        psk: &[u8; 32],
        relay_url: Option<&str>,
        direct_ws_url: Option<&str>,
        issued_at_ms: u64,
        expires_at_ms: u64,
    ) -> Vec<u8> {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(b"DL-PAIR-INVITE-V1");
        buf.extend_from_slice(&version.to_be_bytes());
        encode_len_prefixed(&mut buf, inviter_id.0.as_bytes());
        encode_len_prefixed(&mut buf, inviter_name.as_bytes());
        encode_len_prefixed(&mut buf, inviter_platform.as_bytes());
        buf.extend_from_slice(inviter_verifying_key);
        buf.extend_from_slice(psk);
        encode_len_prefixed(&mut buf, relay_url.unwrap_or("").as_bytes());
        encode_len_prefixed(&mut buf, direct_ws_url.unwrap_or("").as_bytes());
        buf.extend_from_slice(&issued_at_ms.to_be_bytes());
        buf.extend_from_slice(&expires_at_ms.to_be_bytes());
        buf
    }

    pub fn generate(
        identity: &DeviceIdentity,
        relay_url: Option<String>,
        direct_ws_url: Option<String>,
        issued_at_ms: u64,
        ttl_ms: u64,
    ) -> Result<Self> {
        ensure!(ttl_ms > 0, "Pairing invite TTL must be positive");
        ensure!(
            relay_url.is_some() || direct_ws_url.is_some(),
            "Pairing invite requires at least a relay URL or a direct WebSocket URL"
        );
        if let Some(relay) = &relay_url {
            validate_ws_url(relay, "relay")?;
        }
        if let Some(direct) = &direct_ws_url {
            validate_ws_url(direct, "direct peer")?;
        }
        let expires_at_ms = issued_at_ms
            .checked_add(ttl_ms)
            .context("Pairing invite expiry timestamp overflowed")?;
        let psk = random_bytes::<32>()?;
        let transcript = Self::signing_transcript(
            PROTOCOL_VERSION,
            &identity.device_id,
            &identity.display_name,
            &identity.platform,
            &identity.verifying_key,
            &psk,
            relay_url.as_deref(),
            direct_ws_url.as_deref(),
            issued_at_ms,
            expires_at_ms,
        );
        let signature = identity.sign(&transcript);
        Ok(Self {
            version: PROTOCOL_VERSION,
            inviter_id: identity.device_id.clone(),
            inviter_name: identity.display_name.clone(),
            inviter_platform: identity.platform.clone(),
            inviter_verifying_key: identity.verifying_key,
            psk,
            relay_url,
            direct_ws_url,
            issued_at_ms,
            expires_at_ms,
            signature,
        })
    }

    /// Key identifier derived from the 256-bit PSK so handshakes never transmit
    /// the raw PSK on the wire.
    pub fn psk_id(&self) -> [u8; 32] {
        psk_identifier(&self.psk)
    }

    pub fn is_expired(&self, current_ms: u64) -> bool {
        current_ms >= self.expires_at_ms
    }

    pub fn verify(&self, current_ms: u64) -> Result<()> {
        ensure!(
            self.version == PROTOCOL_VERSION,
            "Unsupported pairing invite version: {}",
            self.version
        );
        ensure!(
            !self.inviter_name.trim().is_empty(),
            "Pairing invite display name is empty"
        );
        ensure!(
            !self.inviter_platform.trim().is_empty(),
            "Pairing invite platform is empty"
        );
        ensure!(
            self.relay_url.is_some() || self.direct_ws_url.is_some(),
            "Pairing invite carries no transport URL"
        );
        if let Some(relay) = &self.relay_url {
            validate_ws_url(relay, "relay")?;
        }
        if let Some(direct) = &self.direct_ws_url {
            validate_ws_url(direct, "direct peer")?;
        }
        ensure!(
            self.issued_at_ms < self.expires_at_ms,
            "Pairing invite has an invalid lifetime range"
        );
        ensure!(!self.is_expired(current_ms), "Pairing invite has expired");
        let transcript = Self::signing_transcript(
            self.version,
            &self.inviter_id,
            &self.inviter_name,
            &self.inviter_platform,
            &self.inviter_verifying_key,
            &self.psk,
            self.relay_url.as_deref(),
            self.direct_ws_url.as_deref(),
            self.issued_at_ms,
            self.expires_at_ms,
        );
        DeviceIdentity::verify_signature(
            &self.inviter_verifying_key,
            &self.inviter_id,
            &transcript,
            &self.signature,
        )
    }

    pub fn to_uri(&self) -> Result<String> {
        let mut url = Url::parse("dl-pair://v1").context("Failed to construct dl-pair URI")?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("id", &self.inviter_id.0);
            qp.append_pair("name", &self.inviter_name);
            qp.append_pair("platform", &self.inviter_platform);
            qp.append_pair("vk", &URL_SAFE_NO_PAD.encode(self.inviter_verifying_key));
            qp.append_pair("psk", &URL_SAFE_NO_PAD.encode(self.psk));
            qp.append_pair("iat", &self.issued_at_ms.to_string());
            qp.append_pair("exp", &self.expires_at_ms.to_string());
            if let Some(relay) = &self.relay_url {
                qp.append_pair("relay", relay);
            }
            if let Some(direct) = &self.direct_ws_url {
                qp.append_pair("direct", direct);
            }
            qp.append_pair("sig", &URL_SAFE_NO_PAD.encode(self.signature));
        }
        Ok(url.into())
    }

    pub fn parse_uri_unchecked(uri: &str) -> Result<Self> {
        let parsed = Url::parse(uri.trim()).context("Invalid dl-pair URI")?;
        ensure!(
            parsed.scheme() == "dl-pair",
            "Pairing invite must use dl-pair:// scheme"
        );
        ensure!(
            parsed.host_str() == Some("v1"),
            "Unsupported dl-pair version host; expected dl-pair://v1"
        );
        ensure!(
            parsed.path().is_empty() || parsed.path() == "/",
            "Unexpected path in dl-pair://v1 invite"
        );
        let mut params_map = BTreeMap::<String, String>::new();
        for (k, v) in parsed.query_pairs() {
            let key = k.into_owned();
            ensure!(
                !params_map.contains_key(&key),
                "Duplicate query parameter `{key}` in dl-pair invite"
            );
            params_map.insert(key, v.into_owned());
        }
        let get_req = |key: &str| -> Result<&str> {
            params_map
                .get(key)
                .map(String::as_str)
                .with_context(|| format!("Missing `{key}` in dl-pair invite"))
        };
        let inviter_id = DeviceId(get_req("id")?.to_owned());
        let inviter_name = get_req("name")?.to_owned();
        let inviter_platform = get_req("platform")?.to_owned();
        let inviter_verifying_key = decode_b64_exact::<32>(get_req("vk")?, "vk")?;
        let psk = decode_b64_exact::<32>(get_req("psk")?, "psk")?;
        let issued_at_ms: u64 = get_req("iat")?
            .parse()
            .context("Invalid `iat` timestamp in dl-pair invite")?;
        let expires_at_ms: u64 = get_req("exp")?
            .parse()
            .context("Invalid `exp` timestamp in dl-pair invite")?;
        let relay_url = params_map.get("relay").cloned().filter(|s| !s.is_empty());
        let direct_ws_url = params_map.get("direct").cloned().filter(|s| !s.is_empty());
        let signature = decode_b64_exact::<64>(get_req("sig")?, "sig")?;
        Ok(Self {
            version: PROTOCOL_VERSION,
            inviter_id,
            inviter_name,
            inviter_platform,
            inviter_verifying_key,
            psk,
            relay_url,
            direct_ws_url,
            issued_at_ms,
            expires_at_ms,
            signature,
        })
    }

    pub fn parse_uri(uri: &str, current_ms: u64) -> Result<Self> {
        let invite = Self::parse_uri_unchecked(uri)?;
        invite.verify(current_ms)?;
        Ok(invite)
    }
}

pub fn psk_identifier(psk: &[u8; 32]) -> [u8; 32] {
    sha256_concat(&[b"DL-PAIR-PSK-ID-V1", psk])
}

/// `DL.Runtime.DeviceFederation.SessionRef`: every session is permanently bound
/// to the `owner` device that stores its kernel journal and filesystem workspace.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SessionRef {
    pub owner: DeviceId,
    pub core: Actor,
}

impl SessionRef {
    pub fn new(owner: DeviceId, core: Actor) -> Self {
        Self { owner, core }
    }

    pub fn is_local(&self, local_device: &DeviceId) -> bool {
        &self.owner == local_device
    }
}

/// Multi-device projection of a project folder on its owning device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedProject {
    pub owner: DeviceId,
    pub owner_name: String,
    pub owner_platform: String,
    pub is_local: bool,
    pub reachability: Reachability,
    pub project: Project,
}

/// Multi-device projection of a session across local and paired devices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedSession {
    pub session_ref: SessionRef,
    pub owner_name: String,
    pub owner_platform: String,
    pub is_local: bool,
    pub reachability: Reachability,
    pub title: String,
    pub binding: SessionBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_folder: Option<String>,
    pub status: SessionStatus,
    pub has_live_work: bool,
    pub interactive_allowed: bool,
}

// ============================================================================
// Portable Fork & Cross-Device Fork Types (`DL.Runtime.Fork` & `CrossDeviceFork`)
// ============================================================================

/// `DL.Runtime.Fork.TurnKey`: inherited turns strictly precede local turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "space", content = "key", rename_all = "snake_case")]
pub enum RemoteTurnKey {
    Inherited(u64),
    Local(u64),
}

impl RemoteTurnKey {
    /// `DL.Runtime.Fork.TurnKey.lt`
    pub fn lt(self, other: Self) -> bool {
        match (self, other) {
            (Self::Inherited(a), Self::Inherited(b)) => a < b,
            (Self::Inherited(_), Self::Local(_)) => true,
            (Self::Local(_), Self::Inherited(_)) => false,
            (Self::Local(a), Self::Local(b)) => a < b,
        }
    }

    /// `DL.Runtime.Fork.TurnKey.le`
    pub fn le(self, other: Self) -> bool {
        self == other || self.lt(other)
    }
}

impl PartialOrd for RemoteTurnKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RemoteTurnKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        if self == other {
            std::cmp::Ordering::Equal
        } else if RemoteTurnKey::lt(*self, *other) {
            std::cmp::Ordering::Less
        } else {
            std::cmp::Ordering::Greater
        }
    }
}

/// `DL.Runtime.Fork.Point`: selectable fork or inherited-attachment coordinate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum RemoteForkPoint {
    Owner { key: RemoteTurnKey, ordinal: usize },
    Agent { key: RemoteTurnKey, ordinal: usize },
}

impl RemoteForkPoint {
    pub fn key(self) -> RemoteTurnKey {
        match self {
            Self::Owner { key, .. } | Self::Agent { key, .. } => key,
        }
    }
}

/// `DL.Runtime.Fork.TaggedTurn`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTaggedTurn {
    pub key: RemoteTurnKey,
    pub input: Body,
    pub followups: Vec<Body>,
    pub answers: Vec<Body>,
}

impl RemoteTaggedTurn {
    /// `DL.Runtime.Fork.cutTurn`
    pub fn cut(&self, point: RemoteForkPoint) -> Option<Self> {
        match point {
            RemoteForkPoint::Owner { ordinal, .. } if ordinal <= self.followups.len() => {
                Some(Self {
                    key: self.key,
                    input: self.input.clone(),
                    followups: self.followups[..ordinal].to_vec(),
                    answers: Vec::new(),
                })
            }
            RemoteForkPoint::Agent { ordinal, .. } if ordinal < self.answers.len() => Some(Self {
                key: self.key,
                input: self.input.clone(),
                followups: self.followups.clone(),
                answers: self.answers[..=ordinal].to_vec(),
            }),
            _ => None,
        }
    }
}

/// `DL.Runtime.Fork.through`
pub fn slice_tagged_turns_through(
    turns: &[RemoteTaggedTurn],
    point: RemoteForkPoint,
) -> Option<Vec<RemoteTaggedTurn>> {
    let target_key = point.key();
    let mut prefix = Vec::new();
    for turn in turns {
        if turn.key == target_key {
            let last = turn.cut(point)?;
            prefix.push(last);
            return Some(prefix);
        } else if turn.key.lt(target_key) {
            prefix.push(turn.clone());
        } else {
            return None;
        }
    }
    None
}

/// `DL.Runtime.CrossDeviceFork.ExportedBody`: portable message payload across devices.
/// Attachment contents are carried inline by value; device-local `ThreadLink`
/// references are omitted by construction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedBody {
    pub text: String,
    pub attachments: Vec<String>,
    pub constraints: Vec<String>,
}

/// `DL.Runtime.CrossDeviceFork.ExportedTurn`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedTurn {
    pub input: ExportedBody,
    pub followups: Vec<ExportedBody>,
    pub answers: Vec<ExportedBody>,
}

/// `DL.Runtime.CrossDeviceFork.ExportedTranscript`
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedTranscript {
    pub version: u64,
    pub title: String,
    pub turns: Vec<ExportedTurn>,
}

/// `DL.Runtime.CrossDeviceFork.validExportedBody`
pub fn valid_exported_body(b: &ExportedBody) -> bool {
    !b.text.is_empty() || !b.attachments.is_empty()
}

/// `DL.Runtime.CrossDeviceFork.validExportedTurn`
pub fn valid_exported_turn(t: &ExportedTurn) -> bool {
    valid_exported_body(&t.input)
        && t.followups.iter().all(valid_exported_body)
        && t.answers.iter().all(valid_exported_body)
}

/// `DL.Runtime.CrossDeviceFork.validExportedTranscript`
pub fn valid_exported_transcript(tr: &ExportedTranscript) -> bool {
    tr.version == FORMAT_VERSION
        && !tr.title.is_empty()
        && !tr.turns.is_empty()
        && tr.turns.iter().all(valid_exported_turn)
}

/// `DL.Runtime.CrossDeviceFork.exportBody`
pub fn export_body<F>(mut read_attachment: F, b: &Body) -> Option<ExportedBody>
where
    F: FnMut(u64) -> Option<String>,
{
    let mut attachments = Vec::with_capacity(b.attachments.len());
    for &id in &b.attachments {
        attachments.push(read_attachment(id)?);
    }
    let out = ExportedBody {
        text: b.text.clone(),
        attachments,
        constraints: b.constraints.clone(),
    };
    valid_exported_body(&out).then_some(out)
}

/// `DL.Runtime.CrossDeviceFork.exportTurn`
pub fn export_turn<F>(
    mut read_attachment: F,
    input: &Body,
    followups: &[Body],
    answers: &[Body],
) -> Option<ExportedTurn>
where
    F: FnMut(u64) -> Option<String>,
{
    let exported_input = export_body(&mut read_attachment, input)?;
    let mut exported_followups = Vec::with_capacity(followups.len());
    for body in followups {
        exported_followups.push(export_body(&mut read_attachment, body)?);
    }
    let mut exported_answers = Vec::with_capacity(answers.len());
    for body in answers {
        exported_answers.push(export_body(&mut read_attachment, body)?);
    }
    Some(ExportedTurn {
        input: exported_input,
        followups: exported_followups,
        answers: exported_answers,
    })
}

pub fn export_inherited_turn<F>(read_attachment: F, turn: &InheritedTurn) -> Option<ExportedTurn>
where
    F: FnMut(u64) -> Option<String>,
{
    export_turn(read_attachment, &turn.input, &turn.followups, &turn.answers)
}

/// `DL.Runtime.CrossDeviceFork.exportTitle`
pub fn export_title(session_title: &str, source: Actor) -> String {
    if session_title.is_empty() {
        format!("Session {source}")
    } else {
        session_title.to_owned()
    }
}

/// `DL.Runtime.CrossDeviceFork.exportTranscript` over an already ordered
/// tagged transcript slice.
pub fn export_transcript_turns<F>(
    mut read_attachment: F,
    session_exists: bool,
    session_status: SessionStatus,
    session_title: &str,
    source: Actor,
    transcript: &[RemoteTaggedTurn],
    point: RemoteForkPoint,
) -> Option<ExportedTranscript>
where
    F: FnMut(u64) -> Option<String>,
{
    if !session_exists || session_status != SessionStatus::Active {
        return None;
    }
    let sliced = slice_tagged_turns_through(transcript, point)?;
    let mut turns = Vec::with_capacity(sliced.len());
    for t in &sliced {
        turns.push(export_turn(
            &mut read_attachment,
            &t.input,
            &t.followups,
            &t.answers,
        )?);
    }
    if turns.is_empty() {
        return None;
    }
    Some(ExportedTranscript {
        version: FORMAT_VERSION,
        title: export_title(session_title, source),
        turns,
    })
}

/// `DL.Runtime.CrossDeviceFork.materializeBody`: allocates fresh target-local
/// attachment IDs and zeroes `thread_refs` by construction.
pub fn materialize_body<F>(alloc_attachment: &mut F, eb: &ExportedBody) -> Result<Body>
where
    F: FnMut(&str) -> Result<u64>,
{
    let mut attachments = Vec::with_capacity(eb.attachments.len());
    for content in &eb.attachments {
        attachments.push(alloc_attachment(content)?);
    }
    Ok(Body {
        text: eb.text.clone(),
        attachments,
        constraints: eb.constraints.clone(),
        thread_refs: Vec::new(),
    })
}

/// `DL.Runtime.CrossDeviceFork.materializeTurns` + `Fork.reindex`: densely
/// reindexes imported inherited turns `0..M-1`.
pub fn materialize_turns<F>(
    mut alloc_attachment: F,
    turns: &[ExportedTurn],
) -> Result<Vec<InheritedTurn>>
where
    F: FnMut(&str) -> Result<u64>,
{
    let mut out = Vec::with_capacity(turns.len());
    for (idx, et) in turns.iter().enumerate() {
        let input = materialize_body(&mut alloc_attachment, &et.input)?;
        let mut followups = Vec::with_capacity(et.followups.len());
        for fb in &et.followups {
            followups.push(materialize_body(&mut alloc_attachment, fb)?);
        }
        let mut answers = Vec::with_capacity(et.answers.len());
        for ab in &et.answers {
            answers.push(materialize_body(&mut alloc_attachment, ab)?);
        }
        out.push(InheritedTurn {
            key: idx as u64,
            input,
            followups,
            answers,
        });
    }
    Ok(out)
}

// ============================================================================
// Wire-Safe Supporting Projections for Remote Session Details & Commands
// ============================================================================

/// Portable terminal execution mode (`DL.Terminal.Mode`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTerminalMode {
    #[default]
    Automatic,
    Confirm,
    FullAccess,
}

/// Portable Owner command-review decision (`DL.CommandReview.OwnerDecision`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteCommandDecision {
    ApproveOnce,
    ApproveRemember,
    Deny,
}

/// Pending command review projected to a subscribed remote Owner (`DL.CommandReview.Row`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePendingCommandReview {
    pub id: u64,
    pub session: Actor,
    pub worker: Actor,
    pub request: Request,
    pub call_id: String,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub pending_owner: bool,
}

/// Portable Owner message edit mode (`crate::MessageEditMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteEditMode {
    EditOnly,
    EditAndRedo,
}

impl From<crate::MessageEditMode> for RemoteEditMode {
    fn from(mode: crate::MessageEditMode) -> Self {
        match mode {
            crate::MessageEditMode::EditOnly => Self::EditOnly,
            crate::MessageEditMode::EditAndRedo => Self::EditAndRedo,
        }
    }
}

impl From<RemoteEditMode> for crate::MessageEditMode {
    fn from(mode: RemoteEditMode) -> Self {
        match mode {
            RemoteEditMode::EditOnly => Self::EditOnly,
            RemoteEditMode::EditAndRedo => Self::EditAndRedo,
        }
    }
}

/// Portable conversation ordering entry (`crate::ConversationMessage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteConversationMessage {
    Owner { key: u64, ordinal: usize },
    Reply { key: u64, ordinal: usize },
}

impl From<&crate::ConversationMessage> for RemoteConversationMessage {
    fn from(msg: &crate::ConversationMessage) -> Self {
        match *msg {
            crate::ConversationMessage::Owner(key, ordinal) => Self::Owner { key, ordinal },
            crate::ConversationMessage::Reply(key, ordinal) => Self::Reply { key, ordinal },
        }
    }
}

impl From<RemoteConversationMessage> for crate::ConversationMessage {
    fn from(msg: RemoteConversationMessage) -> Self {
        match msg {
            RemoteConversationMessage::Owner { key, ordinal } => Self::Owner(key, ordinal),
            RemoteConversationMessage::Reply { key, ordinal } => Self::Reply(key, ordinal),
        }
    }
}

/// Scoped attachment origin for `ReadAttachment`: either an inherited message
/// (`DL.Runtime.Fork.previewInheritedAttachment`) or a live/local task body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "origin", rename_all = "snake_case")]
pub enum RemoteAttachmentSource {
    Inherited {
        point: RemoteForkPoint,
    },
    Task {
        request: Request,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow: Option<usize>,
    },
}

// ============================================================================
// Remote Replicas, DeviceDirectory, and Pure Lean State Transitions
// ============================================================================

/// Lightweight summary of one remote session pushed in a peer's directory snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionSummary {
    pub session: Session,
    pub has_live_work: bool,
    pub updated_seq: u64,
}

/// Full remote session projection pushed while subscribed to a session on an
/// online peer. Contains no `PartialEq` derive only where `Job` omits `PartialEq`,
/// while preserving lossless JSON wire serialization.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteSessionDetail {
    pub core: Actor,
    pub detail_seq: u64,
    pub session: Session,
    pub inherited_turns: Vec<InheritedTurn>,
    pub conversation_order: Vec<RemoteConversationMessage>,
    pub tasks: Vec<(Request, Job, Option<Destination>)>,
    #[serde(default, with = "serde_request_map")]
    pub worker_titles: BTreeMap<Request, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_target: Option<Request>,
    pub can_stop: bool,
    pub terminal_mode: RemoteTerminalMode,
    #[serde(default)]
    pub pending_command_reviews: Vec<RemotePendingCommandReview>,
    #[serde(default, with = "serde_trace_map")]
    pub traces: BTreeMap<Request, Vec<TraceStep>>,
    #[serde(default, with = "serde_terminal_outputs")]
    pub terminal_outputs: Vec<TerminalOutput>,
    #[serde(default, with = "serde_request_map")]
    pub stream_previews: BTreeMap<Request, (String, String)>,
}

/// Cached replica state for one paired peer device (`DL.Runtime.DeviceFederation.PeerReplica`).
#[derive(Clone, Debug, Default)]
pub struct PeerReplica {
    pub reachability: Reachability,
    pub max_epoch_seen: u64,
    pub last_seq: u64,
    pub directory_seq: Option<u64>,
    pub projects: BTreeMap<ProjectId, Project>,
    pub summaries: BTreeMap<Actor, RemoteSessionSummary>,
    pub details: BTreeMap<Actor, RemoteSessionDetail>,
    pub previews: BTreeMap<Actor, BTreeMap<Request, (String, String)>>,
    pub subscribed_sessions: BTreeSet<Actor>,
}

/// Routing decision for a command targeting a `SessionRef`
/// (`DL.Runtime.DeviceFederation.RouteDecision`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "route", rename_all = "snake_case")]
pub enum RouteDecision {
    ExecuteLocal {
        core: Actor,
    },
    ForwardRemote {
        peer_id: DeviceId,
        epoch: u64,
        core: Actor,
    },
    RejectOffline {
        peer_id: DeviceId,
    },
    RejectUnknownDevice {
        device_id: DeviceId,
    },
}

/// Authoritative federation directory (`DL.Runtime.DeviceFederation.DeviceDirectory`).
#[derive(Clone, Debug)]
pub struct DeviceDirectory {
    pub local_device: DeviceId,
    pub local_name: String,
    pub local_platform: String,
    pub next_epoch: u64,
    pub paired: BTreeMap<DeviceId, PairedDevice>,
    pub replicas: BTreeMap<DeviceId, PeerReplica>,
}

impl DeviceDirectory {
    pub fn new(
        local_device: DeviceId,
        local_name: impl Into<String>,
        local_platform: impl Into<String>,
    ) -> Self {
        Self {
            local_device,
            local_name: local_name.into(),
            local_platform: local_platform.into(),
            next_epoch: 1,
            paired: BTreeMap::new(),
            replicas: BTreeMap::new(),
        }
    }

    pub fn from_identity(
        identity: &DeviceIdentity,
        paired_devices: BTreeMap<DeviceId, PairedDevice>,
    ) -> Self {
        let mut replicas = BTreeMap::new();
        for peer_id in paired_devices.keys() {
            if peer_id != &identity.device_id {
                replicas.insert(peer_id.clone(), PeerReplica::default());
            }
        }
        Self {
            local_device: identity.device_id.clone(),
            local_name: identity.display_name.clone(),
            local_platform: identity.platform.clone(),
            next_epoch: 1,
            paired: paired_devices
                .into_iter()
                .filter(|(id, _)| id != &identity.device_id)
                .collect(),
            replicas,
        }
    }

    pub fn register_paired(&mut self, peer: PairedDevice) -> Result<()> {
        peer.validate()?;
        ensure!(
            peer.device_id != self.local_device,
            "Cannot pair a device with its own DeviceId"
        );
        let id = peer.device_id.clone();
        self.paired.insert(id.clone(), peer);
        self.replicas.entry(id).or_default();
        Ok(())
    }

    pub fn unpair(&mut self, peer_id: &DeviceId) -> bool {
        let removed = self.paired.remove(peer_id).is_some();
        self.replicas.remove(peer_id);
        removed
    }

    pub fn peer_reachability(&self, peer_id: &DeviceId) -> Reachability {
        if peer_id == &self.local_device {
            return Reachability::Online { epoch: 0 };
        }
        if !self.paired.contains_key(peer_id) {
            return Reachability::Offline;
        }
        self.replicas
            .get(peer_id)
            .map_or(Reachability::Offline, |r| r.reachability)
    }

    pub fn mark_connecting(&mut self, peer_id: &DeviceId) -> bool {
        mark_peer_connecting(self, peer_id)
    }

    pub fn connect_peer(&mut self, peer_id: &DeviceId) -> Option<u64> {
        connect_peer(self, peer_id)
    }

    pub fn connect_peer_with_epoch(&mut self, peer_id: &DeviceId, epoch: u64) -> bool {
        connect_peer_with_epoch(self, peer_id, epoch)
    }

    pub fn route_session_command(&self, target: &SessionRef) -> RouteDecision {
        route_session_command(self, target)
    }

    pub fn accept_directory(
        &mut self,
        peer_id: &DeviceId,
        epoch: u64,
        seq: u64,
        projects: Vec<Project>,
        summaries: Vec<RemoteSessionSummary>,
    ) -> bool {
        accept_directory(self, peer_id, epoch, seq, projects, summaries)
    }

    pub fn accept_session_detail(
        &mut self,
        peer_id: &DeviceId,
        epoch: u64,
        seq: u64,
        detail: RemoteSessionDetail,
    ) -> bool {
        accept_session_detail(self, peer_id, epoch, seq, detail)
    }

    pub fn disconnect_peer(&mut self, peer_id: &DeviceId, epoch: Option<u64>) -> bool {
        disconnect_peer(self, peer_id, epoch)
    }

    pub fn disconnect_all(&mut self) {
        let peers: Vec<DeviceId> = self.replicas.keys().cloned().collect();
        for peer_id in peers {
            disconnect_peer(self, &peer_id, None);
        }
    }

    pub fn subscribe_remote_session(&mut self, target: &SessionRef) -> Option<u64> {
        if target.owner == self.local_device || !self.paired.contains_key(&target.owner) {
            return None;
        }
        let replica = self.replicas.get_mut(&target.owner)?;
        let epoch = replica.reachability.online_epoch()?;
        replica.subscribed_sessions.insert(target.core);
        Some(epoch)
    }

    pub fn unsubscribe_remote_session(&mut self, target: &SessionRef) -> Option<u64> {
        if target.owner == self.local_device {
            return None;
        }
        let replica = self.replicas.get_mut(&target.owner)?;
        replica.subscribed_sessions.remove(&target.core);
        replica.details.remove(&target.core);
        replica.previews.remove(&target.core);
        replica.reachability.online_epoch()
    }

    pub fn effective_summary_live(
        &self,
        peer_id: &DeviceId,
        summary: &RemoteSessionSummary,
    ) -> bool {
        effective_summary_live(self, peer_id, summary)
    }

    pub fn visible_remote_detail(&self, target: &SessionRef) -> Option<&RemoteSessionDetail> {
        visible_remote_detail(self, target)
    }

    pub fn visible_remote_previews(
        &self,
        target: &SessionRef,
    ) -> Option<&BTreeMap<Request, (String, String)>> {
        visible_remote_previews(self, target)
    }

    pub fn remote_interactive_allowed(&self, target: &SessionRef) -> bool {
        remote_interactive_allowed(self, target)
    }

    pub fn unified_sessions<F>(
        &self,
        local_projects: &[Project],
        local_sessions: &[Session],
        local_has_live_work: F,
    ) -> Vec<UnifiedSession>
    where
        F: Fn(Actor) -> bool,
    {
        unified_sessions(self, local_projects, local_sessions, local_has_live_work)
    }

    pub fn unified_projects(&self, local_projects: &[Project]) -> Vec<UnifiedProject> {
        unified_projects(self, local_projects)
    }
}

/// `DL.Runtime.DeviceFederation.acceptSeq`: strict monotonic sequence gate
/// (`last_seq < incoming_seq`, with `last_seq` starting at `0` per epoch).
pub fn accept_seq(last_seq: u64, incoming_seq: u64) -> bool {
    last_seq < incoming_seq
}

/// `DL.Runtime.DeviceFederation.routeSessionCommand`
pub fn route_session_command(dir: &DeviceDirectory, target: &SessionRef) -> RouteDecision {
    if target.owner == dir.local_device {
        return RouteDecision::ExecuteLocal { core: target.core };
    }
    if !valid_device_id(&target.owner) || !dir.paired.contains_key(&target.owner) {
        return RouteDecision::RejectUnknownDevice {
            device_id: target.owner.clone(),
        };
    }
    match dir
        .replicas
        .get(&target.owner)
        .and_then(|r| r.reachability.online_epoch())
    {
        Some(epoch) => RouteDecision::ForwardRemote {
            peer_id: target.owner.clone(),
            epoch,
            core: target.core,
        },
        None => RouteDecision::RejectOffline {
            peer_id: target.owner.clone(),
        },
    }
}

pub fn mark_peer_connecting(dir: &mut DeviceDirectory, peer_id: &DeviceId) -> bool {
    if peer_id == &dir.local_device || !dir.paired.contains_key(peer_id) {
        return false;
    }
    let replica = dir.replicas.entry(peer_id.clone()).or_default();
    if matches!(replica.reachability, Reachability::Offline) {
        replica.reachability = Reachability::Connecting;
        replica.last_seq = 0;
        replica.directory_seq = None;
        replica.details.clear();
        replica.previews.clear();
        for summary in replica.summaries.values_mut() {
            summary.has_live_work = false;
        }
        true
    } else {
        false
    }
}

/// `DL.Runtime.DeviceFederation.connectPeer`: allocates a strictly increasing
/// epoch and resets volatile per-epoch cursors, details, previews, and live flags.
pub fn connect_peer(dir: &mut DeviceDirectory, peer_id: &DeviceId) -> Option<u64> {
    if !valid_device_id(peer_id)
        || peer_id == &dir.local_device
        || !dir.paired.contains_key(peer_id)
    {
        return None;
    }
    let epoch = dir.next_epoch;
    dir.next_epoch = dir.next_epoch.checked_add(1)?;
    if connect_peer_with_epoch(dir, peer_id, epoch) {
        Some(epoch)
    } else {
        None
    }
}

pub fn connect_peer_with_epoch(dir: &mut DeviceDirectory, peer_id: &DeviceId, epoch: u64) -> bool {
    if epoch == 0
        || !valid_device_id(peer_id)
        || peer_id == &dir.local_device
        || !dir.paired.contains_key(peer_id)
    {
        return false;
    }
    let replica = dir.replicas.entry(peer_id.clone()).or_default();
    if epoch <= replica.max_epoch_seen {
        return false;
    }
    replica.max_epoch_seen = epoch;
    if dir.next_epoch <= epoch {
        dir.next_epoch = epoch.saturating_add(1);
    }
    replica.reachability = Reachability::Online { epoch };
    replica.last_seq = 0;
    replica.directory_seq = None;
    replica.details.clear();
    replica.previews.clear();
    for summary in replica.summaries.values_mut() {
        summary.has_live_work = false;
    }
    true
}

/// `DL.Runtime.DeviceFederation.acceptDirectory`: fenced by `(peer_id, epoch)`,
/// monotonic `seq`, and duplicate-free `core` IDs (`Nodup`).
pub fn accept_directory(
    dir: &mut DeviceDirectory,
    peer_id: &DeviceId,
    epoch: u64,
    seq: u64,
    projects: Vec<Project>,
    summaries: Vec<RemoteSessionSummary>,
) -> bool {
    if peer_id == &dir.local_device || !dir.paired.contains_key(peer_id) {
        return false;
    }
    let Some(replica) = dir.replicas.get_mut(peer_id) else {
        return false;
    };
    if replica.reachability != (Reachability::Online { epoch })
        || !accept_seq(replica.last_seq, seq)
    {
        return false;
    }
    let mut seen_cores = BTreeSet::new();
    if !summaries.iter().all(|s| seen_cores.insert(s.session.core)) {
        return false;
    }
    replica.last_seq = seq;
    replica.directory_seq = Some(seq);
    replica.projects = projects.into_iter().map(|p| (p.id, p)).collect();
    replica.summaries = summaries
        .into_iter()
        .map(|mut s| {
            if s.session.status != SessionStatus::Active {
                s.has_live_work = false;
            }
            (s.session.core, s)
        })
        .collect();
    replica
        .details
        .retain(|core, _| replica.summaries.contains_key(core));
    replica.previews.retain(|core, _| {
        replica
            .summaries
            .get(core)
            .is_some_and(|s| s.session.status == SessionStatus::Active && s.has_live_work)
    });
    for (core, detail) in &mut replica.details {
        if let Some(summary) = replica.summaries.get(core) {
            detail.session = summary.session.clone();
            if !summary.has_live_work {
                detail.stream_previews.clear();
                detail.can_stop = false;
            }
        }
    }
    replica
        .subscribed_sessions
        .retain(|core| replica.summaries.contains_key(core));
    true
}

/// `DL.Runtime.DeviceFederation.acceptSessionDetail`: fenced by `(peer_id, epoch)`
/// and monotonic `seq`.
pub fn accept_session_detail(
    dir: &mut DeviceDirectory,
    peer_id: &DeviceId,
    epoch: u64,
    seq: u64,
    mut detail: RemoteSessionDetail,
) -> bool {
    if detail.core != detail.session.core
        || peer_id == &dir.local_device
        || !dir.paired.contains_key(peer_id)
    {
        return false;
    }
    let Some(replica) = dir.replicas.get_mut(peer_id) else {
        return false;
    };
    if replica.reachability != (Reachability::Online { epoch })
        || !accept_seq(replica.last_seq, seq)
    {
        return false;
    }
    replica.last_seq = seq;
    if detail.session.status != SessionStatus::Active {
        detail.can_stop = false;
        detail.stream_previews.clear();
    }
    let has_live_work = detail.session.status == SessionStatus::Active
        && (detail.can_stop || detail.tasks.iter().any(|(_, j, _)| j.phase.live()));
    replica.summaries.insert(
        detail.core,
        RemoteSessionSummary {
            session: detail.session.clone(),
            has_live_work,
            updated_seq: seq,
        },
    );
    if detail.stream_previews.is_empty() {
        replica.previews.remove(&detail.core);
    } else {
        replica
            .previews
            .insert(detail.core, detail.stream_previews.clone());
    }
    replica.details.insert(detail.core, detail);
    true
}

/// `DL.Runtime.DeviceFederation.disconnectPeer`: immediately transitions the
/// replica to `Offline`, resets `has_live_work = false` on all cached summaries,
/// and clears volatile `details` and `previews`. When `epoch` is `Some(ep)`,
/// only disconnects if the replica is currently `.Online { epoch: ep }`.
pub fn disconnect_peer(dir: &mut DeviceDirectory, peer_id: &DeviceId, epoch: Option<u64>) -> bool {
    if peer_id == &dir.local_device {
        return false;
    }
    let Some(replica) = dir.replicas.get_mut(peer_id) else {
        return false;
    };
    match (epoch, replica.reachability) {
        (Some(expected_epoch), Reachability::Online { epoch: current }) => {
            if current != expected_epoch {
                return false;
            }
        }
        (Some(_), Reachability::Offline | Reachability::Connecting) => return false,
        (None, _) => {}
    }
    let was_non_offline = !matches!(replica.reachability, Reachability::Offline);
    replica.reachability = Reachability::Offline;
    replica.last_seq = 0;
    replica.directory_seq = None;
    for summary in replica.summaries.values_mut() {
        summary.has_live_work = false;
    }
    replica.details.clear();
    replica.previews.clear();
    was_non_offline
}

/// `DL.Runtime.DeviceFederation.effectiveSummaryLive`: never reports live work
/// for an offline, connecting, unpaired, or archived remote session.
pub fn effective_summary_live(
    dir: &DeviceDirectory,
    peer_id: &DeviceId,
    summary: &RemoteSessionSummary,
) -> bool {
    peer_id != &dir.local_device
        && dir.paired.contains_key(peer_id)
        && dir
            .replicas
            .get(peer_id)
            .is_some_and(|r| r.reachability.is_online())
        && summary.session.status == SessionStatus::Active
        && summary.has_live_work
}

/// `DL.Runtime.DeviceFederation.visibleRemoteDetail`
pub fn visible_remote_detail<'a>(
    dir: &'a DeviceDirectory,
    target: &SessionRef,
) -> Option<&'a RemoteSessionDetail> {
    if target.owner == dir.local_device || !dir.paired.contains_key(&target.owner) {
        return None;
    }
    let replica = dir.replicas.get(&target.owner)?;
    if !replica.reachability.is_online() {
        return None;
    }
    replica.details.get(&target.core)
}

/// `DL.Runtime.DeviceFederation.visibleRemotePreviews`
pub fn visible_remote_previews<'a>(
    dir: &'a DeviceDirectory,
    target: &SessionRef,
) -> Option<&'a BTreeMap<Request, (String, String)>> {
    if target.owner == dir.local_device || !dir.paired.contains_key(&target.owner) {
        return None;
    }
    let replica = dir.replicas.get(&target.owner)?;
    if !replica.reachability.is_online() {
        return None;
    }
    replica.previews.get(&target.core)
}

pub fn visible_remote_preview<'a>(
    dir: &'a DeviceDirectory,
    peer_id: &DeviceId,
    request: &Request,
) -> Option<(&'a str, &'a str)> {
    let target = SessionRef::new(peer_id.clone(), request.core);
    let map = visible_remote_previews(dir, &target)?;
    map.get(request)
        .map(|(text, thinking)| (text.as_str(), thinking.as_str()))
}

/// `DL.Runtime.DeviceFederation.remoteInteractiveAllowed`
pub fn remote_interactive_allowed(dir: &DeviceDirectory, target: &SessionRef) -> bool {
    if target.owner == dir.local_device || !dir.paired.contains_key(&target.owner) {
        return false;
    }
    dir.replicas.get(&target.owner).is_some_and(|replica| {
        replica.reachability.is_online()
            && replica
                .summaries
                .get(&target.core)
                .is_some_and(|s| s.session.status == SessionStatus::Active)
    })
}

/// `DL.Runtime.DeviceFederation.unifiedProjects`
pub fn unified_projects(dir: &DeviceDirectory, local_projects: &[Project]) -> Vec<UnifiedProject> {
    let mut sorted_local = local_projects.to_vec();
    sorted_local.sort_by_key(|p| p.id);
    let mut out = Vec::new();
    for project in sorted_local {
        out.push(UnifiedProject {
            owner: dir.local_device.clone(),
            owner_name: dir.local_name.clone(),
            owner_platform: dir.local_platform.clone(),
            is_local: true,
            reachability: Reachability::Online { epoch: 0 },
            project,
        });
    }
    for (peer_id, paired) in &dir.paired {
        let reachability = dir.peer_reachability(peer_id);
        if let Some(replica) = dir.replicas.get(peer_id) {
            for project in replica.projects.values() {
                out.push(UnifiedProject {
                    owner: peer_id.clone(),
                    owner_name: paired.display_name.clone(),
                    owner_platform: paired.platform.clone(),
                    is_local: false,
                    reachability,
                    project: project.clone(),
                });
            }
        }
    }
    out
}

/// `DL.Runtime.DeviceFederation.unifiedSessions`
pub fn unified_sessions<F>(
    dir: &DeviceDirectory,
    local_projects: &[Project],
    local_sessions: &[Session],
    local_has_live_work: F,
) -> Vec<UnifiedSession>
where
    F: Fn(Actor) -> bool,
{
    let local_project_map: BTreeMap<ProjectId, &Project> =
        local_projects.iter().map(|p| (p.id, p)).collect();
    let mut sorted_local = local_sessions.to_vec();
    sorted_local.sort_by_key(|s| s.core);

    let mut out = Vec::new();
    for session in sorted_local {
        let (project_name, project_folder) = match session.binding {
            SessionBinding::Unbound => (None, None),
            SessionBinding::Folder(pid) => match local_project_map.get(&pid) {
                Some(p) => (Some(p.name.clone()), Some(p.folder.clone())),
                None => (None, None),
            },
        };
        let active = session.status == SessionStatus::Active;
        out.push(UnifiedSession {
            session_ref: SessionRef::new(dir.local_device.clone(), session.core),
            owner_name: dir.local_name.clone(),
            owner_platform: dir.local_platform.clone(),
            is_local: true,
            reachability: Reachability::Online { epoch: 0 },
            title: session.title,
            binding: session.binding,
            project_name,
            project_folder,
            status: session.status,
            has_live_work: active && local_has_live_work(session.core),
            interactive_allowed: active,
        });
    }

    for (peer_id, paired) in &dir.paired {
        let reachability = dir.peer_reachability(peer_id);
        let Some(replica) = dir.replicas.get(peer_id) else {
            continue;
        };
        for (core, summary) in &replica.summaries {
            let session_ref = SessionRef::new(peer_id.clone(), *core);
            let (project_name, project_folder) = match summary.session.binding {
                SessionBinding::Unbound => (None, None),
                SessionBinding::Folder(pid) => match replica.projects.get(&pid) {
                    Some(p) => (Some(p.name.clone()), Some(p.folder.clone())),
                    None => (None, None),
                },
            };
            out.push(UnifiedSession {
                has_live_work: effective_summary_live(dir, peer_id, summary),
                interactive_allowed: remote_interactive_allowed(dir, &session_ref),
                session_ref,
                owner_name: paired.display_name.clone(),
                owner_platform: paired.platform.clone(),
                is_local: false,
                reachability,
                title: summary.session.title.clone(),
                binding: summary.session.binding,
                project_name,
                project_folder,
                status: summary.session.status,
            });
        }
    }
    out
}

// ============================================================================
// DeviceSecretStore & SQLite Persistence Helpers
// ============================================================================

/// Host secret store for this device's 32-byte Ed25519 signing key seed
/// (analogous to `McpConfigStore`).
pub trait DeviceSecretStore: Send {
    fn load_signing_seed(&self) -> Result<Option<[u8; 32]>>;
    fn save_signing_seed(&self, seed: &[u8; 32]) -> Result<()>;
}

/// Ephemeral in-RAM secret store used by default for `Backend::in_memory()`.
#[derive(Clone, Default)]
pub struct EphemeralDeviceSecretStore {
    seed: Arc<Mutex<Option<[u8; 32]>>>,
}

impl EphemeralDeviceSecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl DeviceSecretStore for EphemeralDeviceSecretStore {
    fn load_signing_seed(&self) -> Result<Option<[u8; 32]>> {
        let guard = self.seed.lock().unwrap_or_else(|e| e.into_inner());
        Ok(*guard)
    }

    fn save_signing_seed(&self, seed: &[u8; 32]) -> Result<()> {
        let mut guard = self.seed.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(*seed);
        Ok(())
    }
}

/// Local file-backed secret store for persistent native workspaces when no
/// OS keychain override is installed.
pub struct FileDeviceSecretStore {
    path: PathBuf,
}

impl FileDeviceSecretStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn in_workspace_dir(dir: &Path) -> Self {
        Self::new(dir.join("device_identity.key"))
    }
}

impl DeviceSecretStore for FileDeviceSecretStore {
    fn load_signing_seed(&self) -> Result<Option<[u8; 32]>> {
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                if bytes.len() == 32 {
                    let mut out = [0u8; 32];
                    out.copy_from_slice(&bytes);
                    Ok(Some(out))
                } else {
                    let trimmed =
                        String::from_utf8(bytes).context("Corrupt device identity key file")?;
                    let decoded = decode_b64_exact::<32>(trimmed.trim(), "device_identity.key")?;
                    Ok(Some(decoded))
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).context("Could not read device identity key file"),
        }
    }

    fn save_signing_seed(&self, seed: &[u8; 32]) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.path.with_extension("key.tmp");
        let encoded = URL_SAFE_NO_PAD.encode(seed);
        {
            use std::io::Write as _;
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).truncate(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp)
                .context("Could not create temporary device identity key file")?;
            file.write_all(encoded.as_bytes())?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path).context("Could not commit device identity key file")?;
        Ok(())
    }
}

pub fn init_schema(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    Ok(())
}

pub fn load_or_create_identity(
    db: &Connection,
    secrets: &dyn DeviceSecretStore,
    default_name: &str,
    platform: &str,
    created_at_ms: u64,
) -> Result<DeviceIdentity> {
    init_schema(db)?;
    let stored_row: Option<(String, String, String, Vec<u8>)> = db
        .query_row(
            "SELECT device_id, display_name, platform, verifying_key FROM device_identity WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;

    let seed = match secrets.load_signing_seed()? {
        Some(existing_seed) => existing_seed,
        None => {
            let generated = random_bytes::<32>()?;
            secrets.save_signing_seed(&generated)?;
            generated
        }
    };

    let preferred_name = stored_row
        .as_ref()
        .map(|(_, name, _, _)| name.as_str())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or(default_name);
    let preferred_platform = if platform.trim().is_empty() {
        stored_row
            .as_ref()
            .map(|(_, _, p, _)| p.as_str())
            .unwrap_or_else(|| DeviceIdentity::default_platform())
    } else {
        platform
    };

    let identity = DeviceIdentity::from_secret_seed(seed, preferred_name, preferred_platform);
    let needs_upsert = match &stored_row {
        None => true,
        Some((db_id, db_name, db_plat, db_vk)) => {
            db_id != &identity.device_id.0
                || db_name != &identity.display_name
                || db_plat != &identity.platform
                || db_vk.as_slice() != identity.verifying_key.as_slice()
        }
    };

    if needs_upsert {
        db.execute(
            "INSERT INTO device_identity (id, device_id, display_name, platform, verifying_key, created_at_ms)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                 device_id = excluded.device_id,
                 display_name = excluded.display_name,
                 platform = excluded.platform,
                 verifying_key = excluded.verifying_key",
            params![
                identity.device_id.0,
                identity.display_name,
                identity.platform,
                identity.verifying_key.as_slice(),
                created_at_ms as i64,
            ],
        )?;
    }

    Ok(identity)
}

pub fn update_device_display_name(
    db: &Connection,
    identity: &mut DeviceIdentity,
    display_name: &str,
) -> Result<()> {
    let trimmed = display_name.trim();
    ensure!(!trimmed.is_empty(), "Device display name must not be empty");
    init_schema(db)?;
    let updated = db.execute(
        "UPDATE device_identity SET display_name = ?1 WHERE id = 1 AND device_id = ?2",
        params![trimmed, identity.device_id.0],
    )?;
    ensure!(updated == 1, "Device identity record is not initialized");
    identity.display_name = trimmed.to_owned();
    Ok(())
}

pub fn load_relay_config(db: &Connection) -> Result<RelayConfig> {
    init_schema(db)?;
    let row = db
        .query_row(
            "SELECT enabled, relay_url, direct_listen_addr, advertise_direct_url, auto_connect
             FROM device_network_config WHERE id = 1",
            [],
            |r| {
                Ok(RelayConfig {
                    enabled: r.get::<_, i64>(0)? != 0,
                    relay_url: r.get(1)?,
                    direct_listen_addr: r.get(2)?,
                    advertise_direct_url: r.get(3)?,
                    auto_connect: r.get::<_, i64>(4)? != 0,
                })
            },
        )
        .optional()?;
    Ok(row.unwrap_or_default())
}

pub fn save_relay_config(db: &Connection, config: &RelayConfig) -> Result<()> {
    config.validate()?;
    init_schema(db)?;
    db.execute(
        "INSERT INTO device_network_config
            (id, enabled, relay_url, direct_listen_addr, advertise_direct_url, auto_connect)
         VALUES (1, ?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET
            enabled = excluded.enabled,
            relay_url = excluded.relay_url,
            direct_listen_addr = excluded.direct_listen_addr,
            advertise_direct_url = excluded.advertise_direct_url,
            auto_connect = excluded.auto_connect",
        params![
            i64::from(config.enabled),
            config.relay_url,
            config.direct_listen_addr,
            config.advertise_direct_url,
            i64::from(config.auto_connect),
        ],
    )?;
    Ok(())
}

pub fn load_browser_relay_config(db: &Connection) -> Result<crate::http_port::BrowserRelayConfig> {
    init_schema(db)?;
    let row = db
        .query_row(
            "SELECT enabled, custom_url FROM browser_relay_config WHERE id = 1",
            [],
            |r| {
                let raw_url: Option<String> = r.get(1)?;
                Ok(crate::http_port::BrowserRelayConfig {
                    enabled: r.get::<_, i64>(0)? != 0,
                    custom_url: raw_url
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                })
            },
        )
        .optional()?;
    Ok(row.unwrap_or_default())
}

pub fn save_browser_relay_config(
    db: &Connection,
    config: &crate::http_port::BrowserRelayConfig,
) -> Result<()> {
    let normalized = config
        .custom_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(url) = normalized {
        crate::http_port::validate_browser_relay_url(url)
            .map_err(|err| anyhow::anyhow!("{err}"))?;
    }
    init_schema(db)?;
    db.execute(
        "INSERT INTO browser_relay_config (id, enabled, custom_url)
         VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET
            enabled = excluded.enabled,
            custom_url = excluded.custom_url",
        params![i64::from(config.enabled), normalized],
    )?;
    Ok(())
}

pub fn load_paired_devices(db: &Connection) -> Result<BTreeMap<DeviceId, PairedDevice>> {
    init_schema(db)?;
    let mut stmt = db.prepare(
        "SELECT device_id, display_name, platform, verifying_key, direct_ws_url, relay_url,
                paired_at_ms, last_seen_ms
         FROM paired_devices ORDER BY device_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Vec<u8>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, i64>(6)? as u64,
            r.get::<_, Option<i64>>(7)?.map(|v| v as u64),
        ))
    })?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (id_raw, display_name, platform, vk_vec, direct_ws_url, relay_url, paired_at_ms, seen) =
            row?;
        let verifying_key: [u8; 32] = vk_vec
            .try_into()
            .map_err(|_| anyhow::anyhow!("Stored paired device verifying key is not 32 bytes"))?;
        let peer = PairedDevice {
            device_id: DeviceId(id_raw),
            display_name,
            platform,
            verifying_key,
            direct_ws_url,
            relay_url,
            paired_at_ms,
            last_seen_ms: seen,
        };
        peer.validate()?;
        map.insert(peer.device_id.clone(), peer);
    }
    Ok(map)
}

pub fn upsert_paired_device(db: &Connection, peer: &PairedDevice) -> Result<()> {
    peer.validate()?;
    init_schema(db)?;
    db.execute(
        "INSERT INTO paired_devices
            (device_id, display_name, platform, verifying_key, direct_ws_url, relay_url, paired_at_ms, last_seen_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(device_id) DO UPDATE SET
            display_name = excluded.display_name,
            platform = excluded.platform,
            verifying_key = excluded.verifying_key,
            direct_ws_url = COALESCE(excluded.direct_ws_url, paired_devices.direct_ws_url),
            relay_url = COALESCE(excluded.relay_url, paired_devices.relay_url),
            last_seen_ms = COALESCE(excluded.last_seen_ms, paired_devices.last_seen_ms)",
        params![
            peer.device_id.0,
            peer.display_name,
            peer.platform,
            peer.verifying_key.as_slice(),
            peer.direct_ws_url,
            peer.relay_url,
            peer.paired_at_ms as i64,
            peer.last_seen_ms.map(|v| v as i64),
        ],
    )?;
    Ok(())
}

pub fn touch_paired_device(
    db: &Connection,
    device_id: &DeviceId,
    last_seen_ms: u64,
) -> Result<bool> {
    init_schema(db)?;
    let updated = db.execute(
        "UPDATE paired_devices SET last_seen_ms = ?1 WHERE device_id = ?2",
        params![last_seen_ms as i64, device_id.0],
    )?;
    Ok(updated > 0)
}

pub fn remove_paired_device(db: &Connection, device_id: &DeviceId) -> Result<bool> {
    init_schema(db)?;
    let deleted = db.execute(
        "DELETE FROM paired_devices WHERE device_id = ?1",
        params![device_id.0],
    )?;
    Ok(deleted > 0)
}

pub fn load_directory(
    db: &Connection,
    secrets: &dyn DeviceSecretStore,
    default_name: &str,
    platform: &str,
    current_ms: u64,
) -> Result<(DeviceIdentity, RelayConfig, DeviceDirectory)> {
    let identity = load_or_create_identity(db, secrets, default_name, platform, current_ms)?;
    let relay_config = load_relay_config(db)?;
    let paired = load_paired_devices(db)?;
    let directory = DeviceDirectory::from_identity(&identity, paired);
    Ok((identity, relay_config, directory))
}

// ============================================================================
// Mutual E2EE Cryptographic Protocol
// 1. Zero-Trust Relay Auth (`RelayHello` / `RelayChallenge` / `RelayAuth`)
// 2. `dl-pair://v1` PSK-Bound Signed X25519 Pairing Handshake
// 3. 2-RTT Mutual Ed25519 + Ephemeral X25519 Session Handshake -> HKDF-SHA256
//    Directional ChaCha20-Poly1305 + Strict Monotonic `seq: u64` AEAD Envelope
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayHello {
    pub protocol_version: u32,
    pub device_id: DeviceId,
    #[serde(with = "serde_b64_32")]
    pub verifying_key: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayChallenge {
    #[serde(with = "serde_b64_32")]
    pub nonce: [u8; 32],
    pub server_time_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayAuth {
    pub device_id: DeviceId,
    #[serde(with = "serde_b64_64")]
    pub signature: [u8; 64],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelayControlFrame {
    Hello(RelayHello),
    Challenge(RelayChallenge),
    Auth(RelayAuth),
    AuthOk {
        device_id: DeviceId,
    },
    AuthError {
        message: String,
    },
    Forward {
        from: DeviceId,
        to: DeviceId,
        #[serde(with = "serde_b64_16")]
        channel_id: [u8; 16],
        #[serde(with = "serde_b64_vec")]
        payload: Vec<u8>,
    },
    PeerUnreachable {
        peer: DeviceId,
        #[serde(with = "serde_b64_16")]
        channel_id: [u8; 16],
    },
}

fn relay_auth_transcript(
    device_id: &DeviceId,
    verifying_key: &[u8; 32],
    challenge: &RelayChallenge,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(160);
    buf.extend_from_slice(b"DL-RELAY-AUTH-V1");
    encode_len_prefixed(&mut buf, device_id.0.as_bytes());
    buf.extend_from_slice(verifying_key);
    buf.extend_from_slice(&challenge.nonce);
    buf.extend_from_slice(&challenge.server_time_ms.to_be_bytes());
    buf
}

impl RelayHello {
    pub fn from_identity(identity: &DeviceIdentity) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            device_id: identity.device_id.clone(),
            verifying_key: identity.verifying_key,
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.protocol_version == PROTOCOL_VERSION,
            "Unsupported relay protocol version: {}",
            self.protocol_version
        );
        ensure!(valid_device_id(&self.device_id), "Invalid relay DeviceId");
        ensure!(
            DeviceId::from_verifying_key_bytes(&self.verifying_key) == self.device_id,
            "Relay hello verifying key does not match DeviceId"
        );
        VerifyingKey::from_bytes(&self.verifying_key)
            .map_err(|_| anyhow::anyhow!("Invalid Ed25519 verifying key in RelayHello"))?;
        Ok(())
    }
}

impl RelayChallenge {
    pub fn generate(server_time_ms: u64) -> Result<Self> {
        Ok(Self {
            nonce: random_bytes::<32>()?,
            server_time_ms,
        })
    }
}

impl RelayAuth {
    pub fn sign(identity: &DeviceIdentity, challenge: &RelayChallenge) -> Self {
        let transcript =
            relay_auth_transcript(&identity.device_id, &identity.verifying_key, challenge);
        Self {
            device_id: identity.device_id.clone(),
            signature: identity.sign(&transcript),
        }
    }

    pub fn verify(&self, hello: &RelayHello, challenge: &RelayChallenge) -> Result<()> {
        hello.validate()?;
        ensure!(
            self.device_id == hello.device_id,
            "RelayAuth DeviceId does not match RelayHello"
        );
        let transcript = relay_auth_transcript(&hello.device_id, &hello.verifying_key, challenge);
        DeviceIdentity::verify_signature(
            &hello.verifying_key,
            &hello.device_id,
            &transcript,
            &self.signature,
        )
    }
}

// ----------------------------------------------------------------------------
// `dl-pair://v1` PSK-Bound Signed X25519 Pairing Handshake
// ----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingRequest {
    #[serde(with = "serde_b64_32")]
    pub psk_id: [u8; 32],
    pub joiner_id: DeviceId,
    pub joiner_name: String,
    pub joiner_platform: String,
    #[serde(with = "serde_b64_32")]
    pub joiner_verifying_key: [u8; 32],
    #[serde(with = "serde_b64_32")]
    pub joiner_ephemeral_x25519: [u8; 32],
    #[serde(with = "serde_b64_32")]
    pub joiner_nonce: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joiner_direct_ws_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joiner_relay_url: Option<String>,
    #[serde(with = "serde_b64_64")]
    pub joiner_sig: [u8; 64],
    #[serde(with = "serde_b64_32")]
    pub psk_mac: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingAccept {
    #[serde(with = "serde_b64_32")]
    pub psk_id: [u8; 32],
    pub inviter_id: DeviceId,
    pub inviter_name: String,
    pub inviter_platform: String,
    #[serde(with = "serde_b64_32")]
    pub inviter_verifying_key: [u8; 32],
    #[serde(with = "serde_b64_32")]
    pub inviter_ephemeral_x25519: [u8; 32],
    #[serde(with = "serde_b64_32")]
    pub inviter_nonce: [u8; 32],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inviter_direct_ws_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inviter_relay_url: Option<String>,
    #[serde(with = "serde_b64_64")]
    pub inviter_sig: [u8; 64],
    #[serde(with = "serde_b64_32")]
    pub confirm_mac: [u8; 32],
}

fn pairing_request_transcript(
    psk_id: &[u8; 32],
    inviter_id: &DeviceId,
    joiner_id: &DeviceId,
    joiner_name: &str,
    joiner_platform: &str,
    joiner_vk: &[u8; 32],
    joiner_epk: &[u8; 32],
    joiner_nonce: &[u8; 32],
    joiner_direct: Option<&str>,
    joiner_relay: Option<&str>,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(320);
    buf.extend_from_slice(b"DL-PAIR-REQ-V1");
    buf.extend_from_slice(psk_id);
    encode_len_prefixed(&mut buf, inviter_id.0.as_bytes());
    encode_len_prefixed(&mut buf, joiner_id.0.as_bytes());
    encode_len_prefixed(&mut buf, joiner_name.as_bytes());
    encode_len_prefixed(&mut buf, joiner_platform.as_bytes());
    buf.extend_from_slice(joiner_vk);
    buf.extend_from_slice(joiner_epk);
    buf.extend_from_slice(joiner_nonce);
    encode_len_prefixed(&mut buf, joiner_direct.unwrap_or("").as_bytes());
    encode_len_prefixed(&mut buf, joiner_relay.unwrap_or("").as_bytes());
    buf
}

fn pairing_accept_transcript(
    req_transcript: &[u8],
    inviter_name: &str,
    inviter_platform: &str,
    inviter_vk: &[u8; 32],
    inviter_epk: &[u8; 32],
    inviter_nonce: &[u8; 32],
    inviter_direct: Option<&str>,
    inviter_relay: Option<&str>,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(req_transcript.len() + 200);
    buf.extend_from_slice(b"DL-PAIR-ACCEPT-V1");
    encode_len_prefixed(&mut buf, req_transcript);
    encode_len_prefixed(&mut buf, inviter_name.as_bytes());
    encode_len_prefixed(&mut buf, inviter_platform.as_bytes());
    buf.extend_from_slice(inviter_vk);
    buf.extend_from_slice(inviter_epk);
    buf.extend_from_slice(inviter_nonce);
    encode_len_prefixed(&mut buf, inviter_direct.unwrap_or("").as_bytes());
    encode_len_prefixed(&mut buf, inviter_relay.unwrap_or("").as_bytes());
    buf
}

/// Ephemeral Joiner state waiting for `PairingAccept`.
pub struct PairingInitiatorState {
    invite: PairingInvite,
    ephemeral_secret: X25519Secret,
    req_transcript: Vec<u8>,
}

impl PairingInitiatorState {
    pub fn start(
        joiner: &DeviceIdentity,
        invite: PairingInvite,
        joiner_direct_ws_url: Option<String>,
        joiner_relay_url: Option<String>,
        current_ms: u64,
    ) -> Result<(Self, PairingRequest)> {
        invite.verify(current_ms)?;
        ensure!(
            joiner.device_id != invite.inviter_id,
            "Cannot pair a device with its own PairingInvite"
        );
        if let Some(direct) = &joiner_direct_ws_url {
            validate_ws_url(direct, "direct peer")?;
        }
        if let Some(relay) = &joiner_relay_url {
            validate_ws_url(relay, "relay")?;
        }
        let ephemeral_secret = X25519Secret::from(random_bytes::<32>()?);
        let joiner_epk = X25519PublicKey::from(&ephemeral_secret).to_bytes();
        let joiner_nonce = random_bytes::<32>()?;
        let psk_id = invite.psk_id();
        let req_transcript = pairing_request_transcript(
            &psk_id,
            &invite.inviter_id,
            &joiner.device_id,
            &joiner.display_name,
            &joiner.platform,
            &joiner.verifying_key,
            &joiner_epk,
            &joiner_nonce,
            joiner_direct_ws_url.as_deref(),
            joiner_relay_url.as_deref(),
        );
        let joiner_sig = joiner.sign(&req_transcript);
        let psk_mac = hmac_sha256(&invite.psk, &[&req_transcript, &joiner_sig])?;
        let request = PairingRequest {
            psk_id,
            joiner_id: joiner.device_id.clone(),
            joiner_name: joiner.display_name.clone(),
            joiner_platform: joiner.platform.clone(),
            joiner_verifying_key: joiner.verifying_key,
            joiner_ephemeral_x25519: joiner_epk,
            joiner_nonce,
            joiner_direct_ws_url,
            joiner_relay_url,
            joiner_sig,
            psk_mac,
        };
        Ok((
            Self {
                invite,
                ephemeral_secret,
                req_transcript,
            },
            request,
        ))
    }

    pub fn invite(&self) -> &PairingInvite {
        &self.invite
    }

    pub fn complete(self, accept: &PairingAccept, current_ms: u64) -> Result<PairedDevice> {
        ensure!(
            accept.psk_id == self.invite.psk_id(),
            "PairingAccept PSK identifier mismatch"
        );
        ensure!(
            accept.inviter_id == self.invite.inviter_id,
            "PairingAccept inviter DeviceId mismatch"
        );
        ensure!(
            accept.inviter_verifying_key == self.invite.inviter_verifying_key,
            "PairingAccept verifying key does not match PairingInvite"
        );
        let peer_epk = X25519PublicKey::from(accept.inviter_ephemeral_x25519);
        let shared = self.ephemeral_secret.diffie_hellman(&peer_epk);
        ensure!(
            shared.was_contributory(),
            "Rejected non-contributory X25519 shared secret during pairing"
        );
        let acc_transcript = pairing_accept_transcript(
            &self.req_transcript,
            &accept.inviter_name,
            &accept.inviter_platform,
            &accept.inviter_verifying_key,
            &accept.inviter_ephemeral_x25519,
            &accept.inviter_nonce,
            accept.inviter_direct_ws_url.as_deref(),
            accept.inviter_relay_url.as_deref(),
        );
        let confirm_key = hkdf_expand::<32>(
            &self.invite.psk,
            shared.as_bytes(),
            b"DL-PAIR-CONFIRM-KEY-V1",
        )?;
        verify_hmac_sha256(
            &confirm_key,
            &[&acc_transcript, &accept.inviter_sig],
            &accept.confirm_mac,
        )?;
        DeviceIdentity::verify_signature(
            &accept.inviter_verifying_key,
            &accept.inviter_id,
            &acc_transcript,
            &accept.inviter_sig,
        )?;
        let paired = PairedDevice {
            device_id: accept.inviter_id.clone(),
            display_name: accept.inviter_name.clone(),
            platform: accept.inviter_platform.clone(),
            verifying_key: accept.inviter_verifying_key,
            direct_ws_url: accept
                .inviter_direct_ws_url
                .clone()
                .or(self.invite.direct_ws_url),
            relay_url: accept.inviter_relay_url.clone().or(self.invite.relay_url),
            paired_at_ms: current_ms,
            last_seen_ms: Some(current_ms),
        };
        paired.validate()?;
        Ok(paired)
    }
}

/// Inviter side of the PSK-bound signed X25519 pairing handshake. Verifies
/// PSK possession in constant time before accepting the peer identity.
pub fn respond_to_pairing_request(
    inviter: &DeviceIdentity,
    invite: &PairingInvite,
    request: &PairingRequest,
    inviter_direct_ws_url: Option<String>,
    inviter_relay_url: Option<String>,
    current_ms: u64,
) -> Result<(PairedDevice, PairingAccept)> {
    invite.verify(current_ms)?;
    ensure!(
        invite.inviter_id == inviter.device_id,
        "PairingInvite was not issued by this device"
    );
    ensure!(
        request.psk_id == invite.psk_id(),
        "PairingRequest PSK identifier does not match active invite"
    );
    ensure!(
        request.joiner_id != inviter.device_id,
        "Rejected self-pairing request"
    );
    let req_transcript = pairing_request_transcript(
        &request.psk_id,
        &inviter.device_id,
        &request.joiner_id,
        &request.joiner_name,
        &request.joiner_platform,
        &request.joiner_verifying_key,
        &request.joiner_ephemeral_x25519,
        &request.joiner_nonce,
        request.joiner_direct_ws_url.as_deref(),
        request.joiner_relay_url.as_deref(),
    );
    // Constant-time PSK MAC check before signature verification or invite consumption.
    verify_hmac_sha256(
        &invite.psk,
        &[&req_transcript, &request.joiner_sig],
        &request.psk_mac,
    )?;
    DeviceIdentity::verify_signature(
        &request.joiner_verifying_key,
        &request.joiner_id,
        &req_transcript,
        &request.joiner_sig,
    )?;

    let ephemeral_secret = X25519Secret::from(random_bytes::<32>()?);
    let inviter_epk = X25519PublicKey::from(&ephemeral_secret).to_bytes();
    let inviter_nonce = random_bytes::<32>()?;
    let peer_epk = X25519PublicKey::from(request.joiner_ephemeral_x25519);
    let shared = ephemeral_secret.diffie_hellman(&peer_epk);
    ensure!(
        shared.was_contributory(),
        "Rejected non-contributory X25519 shared secret during pairing"
    );

    let effective_direct = inviter_direct_ws_url.or_else(|| invite.direct_ws_url.clone());
    let effective_relay = inviter_relay_url.or_else(|| invite.relay_url.clone());
    let acc_transcript = pairing_accept_transcript(
        &req_transcript,
        &inviter.display_name,
        &inviter.platform,
        &inviter.verifying_key,
        &inviter_epk,
        &inviter_nonce,
        effective_direct.as_deref(),
        effective_relay.as_deref(),
    );
    let inviter_sig = inviter.sign(&acc_transcript);
    let confirm_key = hkdf_expand::<32>(&invite.psk, shared.as_bytes(), b"DL-PAIR-CONFIRM-KEY-V1")?;
    let confirm_mac = hmac_sha256(&confirm_key, &[&acc_transcript, &inviter_sig])?;

    let paired = PairedDevice {
        device_id: request.joiner_id.clone(),
        display_name: request.joiner_name.clone(),
        platform: request.joiner_platform.clone(),
        verifying_key: request.joiner_verifying_key,
        direct_ws_url: request.joiner_direct_ws_url.clone(),
        relay_url: request
            .joiner_relay_url
            .clone()
            .or_else(|| invite.relay_url.clone()),
        paired_at_ms: current_ms,
        last_seen_ms: Some(current_ms),
    };
    paired.validate()?;

    let accept = PairingAccept {
        psk_id: request.psk_id,
        inviter_id: inviter.device_id.clone(),
        inviter_name: inviter.display_name.clone(),
        inviter_platform: inviter.platform.clone(),
        inviter_verifying_key: inviter.verifying_key,
        inviter_ephemeral_x25519: inviter_epk,
        inviter_nonce,
        inviter_direct_ws_url: effective_direct,
        inviter_relay_url: effective_relay,
        inviter_sig,
        confirm_mac,
    };
    Ok((paired, accept))
}

// ----------------------------------------------------------------------------
// 2-RTT Mutual Ed25519 + Ephemeral X25519 Session Handshake ->
// HKDF-SHA256 Directional ChaCha20-Poly1305 + Strict Monotonic `seq: u64` AEAD
// ----------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInit {
    pub protocol_version: u32,
    #[serde(with = "serde_b64_16")]
    pub session_tag: [u8; 16],
    pub initiator_id: DeviceId,
    pub responder_id: DeviceId,
    #[serde(with = "serde_b64_32")]
    pub initiator_ephemeral_x25519: [u8; 32],
    #[serde(with = "serde_b64_32")]
    pub initiator_nonce: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionResp {
    #[serde(with = "serde_b64_16")]
    pub session_tag: [u8; 16],
    pub initiator_id: DeviceId,
    pub responder_id: DeviceId,
    #[serde(with = "serde_b64_32")]
    pub responder_ephemeral_x25519: [u8; 32],
    #[serde(with = "serde_b64_32")]
    pub responder_nonce: [u8; 32],
    #[serde(with = "serde_b64_64")]
    pub responder_sig: [u8; 64],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAuth {
    #[serde(with = "serde_b64_16")]
    pub session_tag: [u8; 16],
    #[serde(with = "serde_b64_64")]
    pub initiator_sig: [u8; 64],
    #[serde(with = "serde_b64_32")]
    pub key_confirm: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionReady {
    #[serde(with = "serde_b64_16")]
    pub session_tag: [u8; 16],
    #[serde(with = "serde_b64_32")]
    pub key_confirm: [u8; 32],
}

fn session_transcript_hash(
    session_tag: &[u8; 16],
    initiator_id: &DeviceId,
    responder_id: &DeviceId,
    initiator_vk: &[u8; 32],
    responder_vk: &[u8; 32],
    epk_i: &[u8; 32],
    nonce_i: &[u8; 32],
    epk_r: &[u8; 32],
    nonce_r: &[u8; 32],
) -> [u8; 32] {
    sha256_concat(&[
        b"DL-E2EE-SESSION-TRANSCRIPT-V1",
        session_tag,
        initiator_id.0.as_bytes(),
        responder_id.0.as_bytes(),
        initiator_vk,
        responder_vk,
        epk_i,
        nonce_i,
        epk_r,
        nonce_r,
    ])
}

struct DerivedSessionKeys {
    i_to_r_key: [u8; 32],
    r_to_i_key: [u8; 32],
    i_to_r_nonce_prefix: [u8; 4],
    r_to_i_nonce_prefix: [u8; 4],
    confirm_i: [u8; 32],
    confirm_r: [u8; 32],
}

fn derive_session_keys(
    transcript_hash: &[u8; 32],
    dh_shared: &[u8; 32],
) -> Result<DerivedSessionKeys> {
    Ok(DerivedSessionKeys {
        i_to_r_key: hkdf_expand::<32>(transcript_hash, dh_shared, b"DL-E2EE-KEY-I2R-V1")?,
        r_to_i_key: hkdf_expand::<32>(transcript_hash, dh_shared, b"DL-E2EE-KEY-R2I-V1")?,
        i_to_r_nonce_prefix: hkdf_expand::<4>(transcript_hash, dh_shared, b"DL-E2EE-NONCE-I2R-V1")?,
        r_to_i_nonce_prefix: hkdf_expand::<4>(transcript_hash, dh_shared, b"DL-E2EE-NONCE-R2I-V1")?,
        confirm_i: hkdf_expand::<32>(transcript_hash, dh_shared, b"DL-E2EE-CONFIRM-I-V1")?,
        confirm_r: hkdf_expand::<32>(transcript_hash, dh_shared, b"DL-E2EE-CONFIRM-R-V1")?,
    })
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Initiator state machine across the 2-RTT mutual E2EE session handshake.
pub struct SessionHandshakeInitiator {
    local: DeviceIdentity,
    peer: PairedDevice,
    session_tag: [u8; 16],
    ephemeral_secret: X25519Secret,
    epk_i: [u8; 32],
    nonce_i: [u8; 32],
    pending_cipher: Option<(E2eeSessionCipher, [u8; 32])>,
}

impl SessionHandshakeInitiator {
    pub fn start(local: DeviceIdentity, peer: PairedDevice) -> Result<(Self, SessionInit)> {
        peer.validate()?;
        ensure!(
            local.device_id != peer.device_id,
            "Cannot initiate E2EE session with local DeviceId"
        );
        let session_tag = random_bytes::<16>()?;
        let ephemeral_secret = X25519Secret::from(random_bytes::<32>()?);
        let epk_i = X25519PublicKey::from(&ephemeral_secret).to_bytes();
        let nonce_i = random_bytes::<32>()?;
        let init = SessionInit {
            protocol_version: PROTOCOL_VERSION,
            session_tag,
            initiator_id: local.device_id.clone(),
            responder_id: peer.device_id.clone(),
            initiator_ephemeral_x25519: epk_i,
            initiator_nonce: nonce_i,
        };
        Ok((
            Self {
                local,
                peer,
                session_tag,
                ephemeral_secret,
                epk_i,
                nonce_i,
                pending_cipher: None,
            },
            init,
        ))
    }

    pub fn session_tag(&self) -> &[u8; 16] {
        &self.session_tag
    }

    pub fn handle_resp(&mut self, resp: &SessionResp) -> Result<SessionAuth> {
        ensure!(
            self.pending_cipher.is_none(),
            "SessionHandshakeInitiator already processed SessionResp"
        );
        ensure!(
            resp.session_tag == self.session_tag,
            "SessionResp session_tag mismatch"
        );
        ensure!(
            resp.initiator_id == self.local.device_id && resp.responder_id == self.peer.device_id,
            "SessionResp peer identity mismatch"
        );
        let peer_epk = X25519PublicKey::from(resp.responder_ephemeral_x25519);
        let shared = self.ephemeral_secret.diffie_hellman(&peer_epk);
        ensure!(
            shared.was_contributory(),
            "Rejected non-contributory X25519 shared secret"
        );
        let transcript_hash = session_transcript_hash(
            &self.session_tag,
            &self.local.device_id,
            &self.peer.device_id,
            &self.local.verifying_key,
            &self.peer.verifying_key,
            &self.epk_i,
            &self.nonce_i,
            &resp.responder_ephemeral_x25519,
            &resp.responder_nonce,
        );
        let mut resp_sig_msg = Vec::with_capacity(64);
        resp_sig_msg.extend_from_slice(b"DL-E2EE-RESP-SIG-V1");
        resp_sig_msg.extend_from_slice(&transcript_hash);
        DeviceIdentity::verify_signature(
            &self.peer.verifying_key,
            &self.peer.device_id,
            &resp_sig_msg,
            &resp.responder_sig,
        )?;

        let mut init_sig_msg = Vec::with_capacity(64);
        init_sig_msg.extend_from_slice(b"DL-E2EE-INIT-SIG-V1");
        init_sig_msg.extend_from_slice(&transcript_hash);
        let initiator_sig = self.local.sign(&init_sig_msg);

        let keys = derive_session_keys(&transcript_hash, shared.as_bytes())?;
        let cipher = E2eeSessionCipher::new(
            self.session_tag,
            self.local.device_id.clone(),
            self.peer.device_id.clone(),
            keys.i_to_r_key,
            keys.i_to_r_nonce_prefix,
            keys.r_to_i_key,
            keys.r_to_i_nonce_prefix,
        )?;
        self.pending_cipher = Some((cipher, keys.confirm_r));

        Ok(SessionAuth {
            session_tag: self.session_tag,
            initiator_sig,
            key_confirm: keys.confirm_i,
        })
    }

    pub fn finalize(mut self, ready: &SessionReady) -> Result<E2eeSessionCipher> {
        ensure!(
            ready.session_tag == self.session_tag,
            "SessionReady session_tag mismatch"
        );
        let (cipher, expected_confirm_r) = self
            .pending_cipher
            .take()
            .context("SessionReady arrived before SessionResp")?;
        ensure!(
            constant_time_eq_32(&ready.key_confirm, &expected_confirm_r),
            "Responder key confirmation tag mismatch"
        );
        Ok(cipher)
    }
}

/// Responder state machine across the 2-RTT mutual E2EE session handshake.
pub struct SessionHandshakeResponder {
    peer: PairedDevice,
    session_tag: [u8; 16],
    transcript_hash: [u8; 32],
    expected_confirm_i: [u8; 32],
    confirm_r: [u8; 32],
    cipher: E2eeSessionCipher,
}

impl SessionHandshakeResponder {
    pub fn respond(
        local: &DeviceIdentity,
        peer: PairedDevice,
        init: &SessionInit,
    ) -> Result<(Self, SessionResp)> {
        peer.validate()?;
        ensure!(
            init.protocol_version == PROTOCOL_VERSION,
            "Unsupported E2EE session protocol version: {}",
            init.protocol_version
        );
        ensure!(
            init.responder_id == local.device_id,
            "SessionInit responder_id does not match local DeviceId"
        );
        ensure!(
            init.initiator_id == peer.device_id && init.initiator_id != local.device_id,
            "SessionInit initiator_id mismatch"
        );

        let ephemeral_secret = X25519Secret::from(random_bytes::<32>()?);
        let epk_r = X25519PublicKey::from(&ephemeral_secret).to_bytes();
        let nonce_r = random_bytes::<32>()?;
        let peer_epk = X25519PublicKey::from(init.initiator_ephemeral_x25519);
        let shared = ephemeral_secret.diffie_hellman(&peer_epk);
        ensure!(
            shared.was_contributory(),
            "Rejected non-contributory X25519 shared secret"
        );

        let transcript_hash = session_transcript_hash(
            &init.session_tag,
            &peer.device_id,
            &local.device_id,
            &peer.verifying_key,
            &local.verifying_key,
            &init.initiator_ephemeral_x25519,
            &init.initiator_nonce,
            &epk_r,
            &nonce_r,
        );
        let mut resp_sig_msg = Vec::with_capacity(64);
        resp_sig_msg.extend_from_slice(b"DL-E2EE-RESP-SIG-V1");
        resp_sig_msg.extend_from_slice(&transcript_hash);
        let responder_sig = local.sign(&resp_sig_msg);

        let keys = derive_session_keys(&transcript_hash, shared.as_bytes())?;
        let cipher = E2eeSessionCipher::new(
            init.session_tag,
            local.device_id.clone(),
            peer.device_id.clone(),
            keys.r_to_i_key,
            keys.r_to_i_nonce_prefix,
            keys.i_to_r_key,
            keys.i_to_r_nonce_prefix,
        )?;

        let resp = SessionResp {
            session_tag: init.session_tag,
            initiator_id: peer.device_id.clone(),
            responder_id: local.device_id.clone(),
            responder_ephemeral_x25519: epk_r,
            responder_nonce: nonce_r,
            responder_sig,
        };
        Ok((
            Self {
                peer,
                session_tag: init.session_tag,
                transcript_hash,
                expected_confirm_i: keys.confirm_i,
                confirm_r: keys.confirm_r,
                cipher,
            },
            resp,
        ))
    }

    pub fn session_tag(&self) -> &[u8; 16] {
        &self.session_tag
    }

    pub fn finalize(self, auth: &SessionAuth) -> Result<(E2eeSessionCipher, SessionReady)> {
        ensure!(
            auth.session_tag == self.session_tag,
            "SessionAuth session_tag mismatch"
        );
        let mut init_sig_msg = Vec::with_capacity(64);
        init_sig_msg.extend_from_slice(b"DL-E2EE-INIT-SIG-V1");
        init_sig_msg.extend_from_slice(&self.transcript_hash);
        DeviceIdentity::verify_signature(
            &self.peer.verifying_key,
            &self.peer.device_id,
            &init_sig_msg,
            &auth.initiator_sig,
        )?;
        ensure!(
            constant_time_eq_32(&auth.key_confirm, &self.expected_confirm_i),
            "Initiator key confirmation tag mismatch"
        );
        let ready = SessionReady {
            session_tag: self.session_tag,
            key_confirm: self.confirm_r,
        };
        Ok((self.cipher, ready))
    }
}

/// Authenticated encrypted envelope with strict monotonic `seq: u64`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AeadEnvelope {
    #[serde(with = "serde_b64_16")]
    pub session_tag: [u8; 16],
    pub seq: u64,
    #[serde(with = "serde_b64_vec")]
    pub ciphertext: Vec<u8>,
}

const AEAD_ENVELOPE_MAGIC: [u8; 4] = *b"DLE1";

impl AeadEnvelope {
    /// Compact binary wire encoding (`4B magic + 16B session_tag + 8B seq + 4B len + ciphertext`)
    /// avoiding 33% base64 overhead on binary WebSocket frames.
    pub fn to_wire_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(32 + self.ciphertext.len());
        buf.extend_from_slice(&AEAD_ENVELOPE_MAGIC);
        buf.extend_from_slice(&self.session_tag);
        buf.extend_from_slice(&self.seq.to_be_bytes());
        buf.extend_from_slice(&(self.ciphertext.len() as u32).to_be_bytes());
        buf.extend_from_slice(&self.ciphertext);
        buf
    }

    pub fn from_wire_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() >= 32, "Truncated AEAD envelope header");
        ensure!(
            bytes[..4] == AEAD_ENVELOPE_MAGIC,
            "Invalid AEAD envelope magic"
        );
        let mut session_tag = [0u8; 16];
        session_tag.copy_from_slice(&bytes[4..20]);
        let seq = u64::from_be_bytes(bytes[20..28].try_into().unwrap());
        let ct_len = u32::from_be_bytes(bytes[28..32].try_into().unwrap()) as usize;
        ensure!(
            bytes.len() == 32 + ct_len,
            "AEAD envelope length mismatch: expected {}, got {}",
            32 + ct_len,
            bytes.len()
        );
        Ok(Self {
            session_tag,
            seq,
            ciphertext: bytes[32..].to_vec(),
        })
    }
}

/// Directional ChaCha20-Poly1305 AEAD session cipher enforcing strict monotonic
/// `seq: u64` without advancing the receiver window on unauthenticated forgeries.
pub struct E2eeSessionCipher {
    session_tag: [u8; 16],
    local_device: DeviceId,
    remote_device: DeviceId,
    tx_cipher: ChaCha20Poly1305,
    tx_nonce_prefix: [u8; 4],
    tx_next_seq: u64,
    rx_cipher: ChaCha20Poly1305,
    rx_nonce_prefix: [u8; 4],
    rx_last_seq: u64,
}

impl E2eeSessionCipher {
    fn new(
        session_tag: [u8; 16],
        local_device: DeviceId,
        remote_device: DeviceId,
        tx_key: [u8; 32],
        tx_nonce_prefix: [u8; 4],
        rx_key: [u8; 32],
        rx_nonce_prefix: [u8; 4],
    ) -> Result<Self> {
        let tx_cipher = ChaCha20Poly1305::new_from_slice(&tx_key)
            .map_err(|_| anyhow::anyhow!("Invalid ChaCha20-Poly1305 transmit key"))?;
        let rx_cipher = ChaCha20Poly1305::new_from_slice(&rx_key)
            .map_err(|_| anyhow::anyhow!("Invalid ChaCha20-Poly1305 receive key"))?;
        Ok(Self {
            session_tag,
            local_device,
            remote_device,
            tx_cipher,
            tx_nonce_prefix,
            tx_next_seq: 1,
            rx_cipher,
            rx_nonce_prefix,
            rx_last_seq: 0,
        })
    }

    pub fn session_tag(&self) -> &[u8; 16] {
        &self.session_tag
    }

    pub fn local_device(&self) -> &DeviceId {
        &self.local_device
    }

    pub fn remote_device(&self) -> &DeviceId {
        &self.remote_device
    }

    pub fn last_received_seq(&self) -> u64 {
        self.rx_last_seq
    }

    fn build_aad(
        session_tag: &[u8; 16],
        sender: &DeviceId,
        receiver: &DeviceId,
        seq: u64,
    ) -> Vec<u8> {
        let mut aad = Vec::with_capacity(168);
        aad.extend_from_slice(b"DL-E2EE-AAD-V1");
        aad.extend_from_slice(session_tag);
        encode_len_prefixed(&mut aad, sender.0.as_bytes());
        encode_len_prefixed(&mut aad, receiver.0.as_bytes());
        aad.extend_from_slice(&seq.to_be_bytes());
        aad
    }

    fn build_nonce(prefix: &[u8; 4], seq: u64) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(prefix);
        nonce[4..].copy_from_slice(&seq.to_be_bytes());
        nonce
    }

    pub fn seal(&mut self, plaintext: &[u8]) -> Result<AeadEnvelope> {
        if self.tx_next_seq == 0 || self.tx_next_seq == u64::MAX {
            bail!("AEAD session sequence space exhausted; rekey required");
        }
        let seq = self.tx_next_seq;
        self.tx_next_seq += 1;

        let nonce_bytes = Self::build_nonce(&self.tx_nonce_prefix, seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let aad = Self::build_aad(
            &self.session_tag,
            &self.local_device,
            &self.remote_device,
            seq,
        );
        let ciphertext = self
            .tx_cipher
            .encrypt(
                nonce,
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("ChaCha20-Poly1305 encryption failed"))?;
        Ok(AeadEnvelope {
            session_tag: self.session_tag,
            seq,
            ciphertext,
        })
    }

    pub fn open(&mut self, envelope: &AeadEnvelope) -> Result<Vec<u8>> {
        ensure!(
            envelope.session_tag == self.session_tag,
            "AEAD envelope session_tag mismatch"
        );
        ensure!(
            accept_seq(self.rx_last_seq, envelope.seq),
            "Rejected replayed or out-of-order AEAD sequence {} (last {})",
            envelope.seq,
            self.rx_last_seq
        );
        let nonce_bytes = Self::build_nonce(&self.rx_nonce_prefix, envelope.seq);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let aad = Self::build_aad(
            &self.session_tag,
            &self.remote_device,
            &self.local_device,
            envelope.seq,
        );
        let plaintext = self
            .rx_cipher
            .decrypt(
                nonce,
                Payload {
                    msg: &envelope.ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("ChaCha20-Poly1305 authentication failed"))?;
        // Advance monotonic cursor ONLY after Poly1305 MAC succeeds.
        self.rx_last_seq = envelope.seq;
        Ok(plaintext)
    }
}

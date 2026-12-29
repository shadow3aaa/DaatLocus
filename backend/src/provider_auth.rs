//! Device-code, OAuth credential and provider-routing boundary.
//!
//! The Lean contract describes state and binding; this adapter observes the
//! provider's actual HTTP responses.

use crate::config::Provider;
use crate::http_port::{self, HttpError, HttpRequest, HttpResponseHead, RedirectPolicy};
use crate::time_port::{Duration, SystemTime, UNIX_EPOCH};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(not(target_family = "wasm"))]
use std::fs;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use url::Url;

#[derive(Debug)]
pub(crate) struct AuthHttpStatusError(pub u16);

impl std::fmt::Display for AuthHttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}", self.0)
    }
}

impl std::error::Error for AuthHttpStatusError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderWire {
    ChatCompletions,
    Messages,
    Responses,
    CodexEvents,
    Gemini,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthRealm {
    Codex,
    OpenCode,
    Copilot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    Openai,
    OpenaiCompatible,
    Anthropic,
    GithubCopilot,
    Codex,
    CodexApiKey,
    OpenCodeZen,
    OpenCodeGo,
    Gemini,
}

impl ProviderKind {
    pub(crate) fn device_oauth(self) -> bool {
        matches!(
            self,
            Self::GithubCopilot | Self::Codex | Self::OpenCodeZen | Self::OpenCodeGo
        )
    }

    pub fn route(self) -> (ProviderWire, Option<AuthRealm>) {
        match self {
            Self::Openai | Self::OpenaiCompatible => (ProviderWire::ChatCompletions, None),
            Self::Anthropic => (ProviderWire::Messages, None),
            Self::GithubCopilot => (ProviderWire::ChatCompletions, Some(AuthRealm::Copilot)),
            Self::Codex => (ProviderWire::CodexEvents, Some(AuthRealm::Codex)),
            Self::CodexApiKey => (ProviderWire::Responses, None),
            Self::OpenCodeZen | Self::OpenCodeGo => {
                (ProviderWire::ChatCompletions, Some(AuthRealm::OpenCode))
            }
            Self::Gemini => (ProviderWire::Gemini, None),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Credential {
    pub access_token: String,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at_ms: i64,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub org_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredCredential {
    pub provider: String,
    pub credential: Credential,
    #[serde(default)]
    pub imported_from: Option<PathBuf>,
    #[serde(default)]
    pub external_refresh: bool,
}

/// A captured account binding. A replacement gets a new file or memory cell,
/// so I/O from an older request cannot overwrite a newly bound account.
#[derive(Clone)]
pub(crate) enum OAuthBinding {
    File(PathBuf),
    Memory {
        seed: Option<PathBuf>,
        cell: Arc<Mutex<Option<StoredCredential>>>,
    },
}

impl Provider {
    /// Default client identity for inference, not for authentication endpoints.
    pub fn default_user_agent(&self) -> &'static str {
        if self.kind() == ProviderKind::GithubCopilot {
            COPILOT_USER_AGENT
        } else {
            concat!("DL/", env!("CARGO_PKG_VERSION"))
        }
    }

    pub(crate) fn oauth_file(&self) -> Option<&str> {
        match self {
            Self::Codex {
                api_key: None,
                auth_file,
                ..
            } => auth_file.as_deref(),
            Self::GithubCopilot { auth_file, .. }
            | Self::OpenCodeZen { auth_file }
            | Self::OpenCodeGo { auth_file } => Some(auth_file.as_str()),
            _ => None,
        }
        .filter(|file| !file.is_empty())
    }
}

impl OAuthBinding {
    pub(crate) fn memory(seed: Option<PathBuf>, stored: Option<StoredCredential>) -> Self {
        Self::Memory {
            seed,
            cell: Arc::new(Mutex::new(stored)),
        }
    }

    async fn resolve_async(&self, provider: &Provider, for_request: bool) -> Result<ResolvedAuth> {
        match self {
            Self::File(path) => {
                resolve_oauth(provider, read_credential(path)?, for_request, |next| {
                    write_credential(path, &next)
                })
                .await
            }
            Self::Memory { seed, cell } => {
                let stored = {
                    let current = cell
                        .lock()
                        .map_err(|_| anyhow::anyhow!("OAuth binding is unavailable"))?;
                    match &*current {
                        Some(stored) => stored.clone(),
                        None => read_credential(
                            seed.as_deref().context("OAuth binding is unavailable")?,
                        )?,
                    }
                };
                resolve_oauth(provider, stored, for_request, |next| {
                    let mut current = cell
                        .lock()
                        .map_err(|_| anyhow::anyhow!("OAuth binding is unavailable"))?;
                    *current = Some(next);
                    Ok(())
                })
                .await
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollState {
    Pending,
    SlowDown,
    Denied,
    Expired,
    Failed,
    Ready,
}

/// An editor owns the device challenge, independently of saved configuration.
pub struct ProviderLogin {
    kind: ProviderKind,
    challenge: DeviceChallenge,
}

#[derive(Clone)]
pub struct ProviderAuthorization {
    pub(crate) kind: ProviderKind,
    pub(crate) credential: std::sync::Arc<Credential>,
}

impl ProviderLogin {
    pub async fn start_async(kind: ProviderKind) -> Result<Self> {
        ensure!(kind.device_oauth(), "provider does not use device sign-in");
        let mut challenge = start_device_async(kind).await?;
        challenge.next_poll_at_ms = next_poll(challenge.interval_secs);
        Ok(Self { kind, challenge })
    }

    pub fn start(kind: ProviderKind) -> Result<Self> {
        #[cfg(not(target_family = "wasm"))]
        {
            crate::spawn_port::block_on_native(Self::start_async(kind))
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = kind;
            bail!("Synchronous device OAuth start is unavailable on WASM; use start_async")
        }
    }

    pub fn challenge(&self) -> &DeviceChallenge {
        &self.challenge
    }

    pub async fn poll_async(&mut self) -> Result<(PollState, Option<ProviderAuthorization>)> {
        let expired = |challenge: &DeviceChallenge| {
            challenge.expires_at_ms > 0 && challenge.expires_at_ms <= now_ms()
        };
        if expired(&self.challenge) {
            return Ok((PollState::Expired, None));
        }
        if self.challenge.next_poll_at_ms > now_ms() {
            return Ok((PollState::Pending, None));
        }
        let (status, credential) = poll_device_async(self.kind, &self.challenge).await?;
        if expired(&self.challenge) {
            return Ok((PollState::Expired, None));
        }
        if status == PollState::SlowDown {
            self.challenge.interval_secs = self.challenge.interval_secs.saturating_add(5);
        }
        self.challenge.next_poll_at_ms = next_poll(self.challenge.interval_secs);
        let authorization = if status == PollState::Ready {
            let credential = credential
                .filter(|value| !value.access_token.trim().is_empty())
                .context("provider returned no access token")?;
            Some(ProviderAuthorization {
                kind: self.kind,
                credential: std::sync::Arc::new(credential),
            })
        } else {
            None
        };
        Ok((status, authorization))
    }

    pub fn poll(&mut self) -> Result<(PollState, Option<ProviderAuthorization>)> {
        #[cfg(not(target_family = "wasm"))]
        {
            crate::spawn_port::block_on_native(self.poll_async())
        }
        #[cfg(target_family = "wasm")]
        {
            bail!("Synchronous device OAuth polling is unavailable on WASM; use poll_async")
        }
    }
}

fn next_poll(seconds: u64) -> i64 {
    now_ms().saturating_add(i64::try_from(seconds.saturating_mul(1000)).unwrap_or(i64::MAX))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceChallenge {
    pub id: String,
    pub user_code: String,
    pub verification_url: String,
    pub expires_at_ms: i64,
    pub interval_secs: u64,
    pub next_poll_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthSlot {
    pub revision: u64,
    pub challenge: Option<DeviceChallenge>,
    pub credential: Option<Credential>,
}

impl Default for AuthSlot {
    fn default() -> Self {
        Self {
            revision: 0,
            challenge: None,
            credential: None,
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub fn now_millis() -> i64 {
    now_ms()
}

pub fn min_poll_interval(seconds: u64) -> u64 {
    seconds.max(5)
}
pub fn refresh_due(expires_at_ms: i64, now: i64) -> bool {
    expires_at_ms > 0 && expires_at_ms <= now.saturating_add(60_000)
}

pub fn start(slot: &mut AuthSlot, challenge: DeviceChallenge) -> u64 {
    slot.revision = slot.revision.wrapping_add(1);
    slot.challenge = Some(DeviceChallenge {
        interval_secs: min_poll_interval(challenge.interval_secs),
        next_poll_at_ms: now_ms()
            .saturating_add((min_poll_interval(challenge.interval_secs) as i64) * 1000),
        ..challenge
    });
    slot.revision
}

pub fn cancel(slot: &mut AuthSlot) {
    slot.revision = slot.revision.wrapping_add(1);
    slot.challenge = None;
}

pub fn finish(
    slot: &mut AuthSlot,
    revision: u64,
    result: PollState,
    credential: Option<Credential>,
) -> bool {
    if slot.revision != revision {
        return false;
    }
    match result {
        PollState::Ready => {
            slot.credential = credential;
            slot.challenge = None;
            slot.revision = slot.revision.wrapping_add(1);
            true
        }
        PollState::Denied | PollState::Expired | PollState::Failed => {
            slot.challenge = None;
            slot.revision = slot.revision.wrapping_add(1);
            false
        }
        PollState::Pending | PollState::SlowDown => true,
    }
}

#[cfg(target_family = "wasm")]
pub(crate) fn web_oauth_key(path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && !n.contains(".."))
        .context("invalid credential filename")?;
    Ok(format!("oauth/{name}"))
}

pub fn write_credential(path: &Path, value: &StoredCredential) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    #[cfg(not(target_family = "wasm"))]
    {
        let parent = path.parent().context("credential path has no parent")?;
        fs::create_dir_all(parent)?;
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, bytes)?;
        fs::rename(&temporary, path)?;
        Ok(())
    }
    #[cfg(target_family = "wasm")]
    {
        let key = web_oauth_key(path)?;
        crate::web_vfs::write_config_file_atomic(&key, &bytes).map_err(|err| anyhow::anyhow!(err))
    }
}

pub fn read_credential(path: &Path) -> Result<StoredCredential> {
    #[cfg(not(target_family = "wasm"))]
    let bytes = fs::read(path).context("credential file is unavailable")?;
    #[cfg(target_family = "wasm")]
    let bytes = {
        let key = web_oauth_key(path)?;
        crate::web_vfs::read_config_file(&key).context("credential file is unavailable")?
    };
    let value: StoredCredential =
        serde_json::from_slice(&bytes).context("credential file is invalid")?;
    ensure!(
        !value.credential.access_token.trim().is_empty(),
        "credential has no access token"
    );
    Ok(value)
}

pub fn import_external(
    path: &Path,
    provider: String,
    expected_subject: Option<&str>,
) -> Result<StoredCredential> {
    #[cfg(target_family = "wasm")]
    {
        let _ = (path, provider, expected_subject);
        bail!("external host credential files are unavailable in the browser")
    }
    #[cfg(not(target_family = "wasm"))]
    {
        let bytes = fs::read(path).context("external credential file is unavailable")?;
        let value = match serde_json::from_slice::<StoredCredential>(&bytes) {
            Ok(value) => value,
            Err(_) => {
                let json: Value = serde_json::from_slice(&bytes)
                    .context("external credential file is invalid")?;
                let tokens = json
                    .get("tokens")
                    .and_then(Value::as_object)
                    .context("external credential file has no tokens object")?;
                let access_token = tokens
                    .get("access_token")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .context("external credential has no access token")?;
                StoredCredential {
                    provider: provider.clone(),
                    credential: Credential {
                        access_token: access_token.to_owned(),
                        id_token: tokens
                            .get("id_token")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        refresh_token: tokens
                            .get("refresh_token")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        expires_at_ms: 0,
                        account_id: tokens
                            .get("account_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        subject: None,
                        server: None,
                        org_id: None,
                    },
                    imported_from: Some(path.to_owned()),
                    external_refresh: true,
                }
            }
        };
        if let (Some(expected), Some(actual)) =
            (expected_subject, value.credential.subject.as_deref())
        {
            ensure!(
                expected == actual,
                "external credential identity changed; import it again"
            );
        }
        ensure!(
            value.credential.expires_at_ms <= 0
                || !refresh_due(value.credential.expires_at_ms, now_ms()),
            "external credential is expired"
        );
        Ok(StoredCredential {
            provider,
            imported_from: Some(path.to_owned()),
            external_refresh: true,
            ..value
        })
    }
}

const GITHUB_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_ISSUER: &str = "https://auth.openai.com";
const OPENCODE_SERVER: &str = "https://opencode.ai/console";
const OPENCODE_CLIENT_ID: &str = "opencode-cli";
const CODEX_DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub(crate) const CODEX_ACCOUNT_HEADER: &str = "chatgpt-account-id";
const CODEX_REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.26.7";
const COPILOT_EDITOR_VERSION: &str = "vscode/1.96.2";
const COPILOT_API_VERSION: &str = "2025-04-01";
const COPILOT_EXCHANGE_URL: &str = "https://api.github.com/copilot_internal/v2/token";
pub(crate) const COPILOT_DEFAULT_BASE: &str = "https://api.individual.githubcopilot.com";

/// DL.ProviderAuth.geminiBase
pub(crate) fn gemini_base(configured: &str) -> String {
    let base = configured.trim().trim_end_matches('/');
    if base.is_empty() || base.ends_with("/v1beta") {
        base.to_owned()
    } else {
        format!("{base}/v1beta")
    }
}

/// DL.ProviderAuth.geminiEndpoint
pub(crate) fn gemini_endpoint(configured: &str, model: &str, streamed: bool) -> Option<String> {
    let base = gemini_base(configured);
    if base.is_empty() {
        return None;
    }
    let method = if streamed {
        "streamGenerateContent?alt=sse"
    } else {
        "generateContent"
    };
    Some(format!("{base}/models/{model}:{method}"))
}

/// DL.ProviderAuth.inferenceAuthHeader
pub(crate) fn inference_auth_header(
    kind: ProviderKind,
    token: Option<&str>,
) -> Option<(&'static str, String)> {
    let token = token.filter(|value| !value.is_empty())?;
    match kind {
        ProviderKind::Anthropic => Some(("x-api-key", token.to_owned())),
        ProviderKind::Gemini => Some(("x-goog-api-key", token.to_owned())),
        _ => Some(("Authorization", format!("Bearer {token}"))),
    }
}

/// The debug fixture swaps only the transport for fixed Copilot URLs. It is
/// unavailable in release builds and accepts only an explicit loopback port.
pub(crate) fn copilot_transport(url: &str) -> std::borrow::Cow<'_, str> {
    #[cfg(all(debug_assertions, feature = "test-fixtures"))]
    if let Ok(port) = std::env::var("DL_COPILOT_FIXTURE_PORT")
        .unwrap_or_default()
        .parse::<u16>()
        && port != 0
        && let Ok(target) = Url::parse(url)
    {
        return format!("http://127.0.0.1:{port}{}", target.path()).into();
    }
    url.into()
}

fn endpoint_env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

#[derive(Clone, Debug)]
pub struct ResolvedAuth {
    pub token: Option<String>,
    pub base_url: Option<String>,
    pub headers: Vec<(String, String)>,
    pub(crate) continuation_identity: Option<[u8; 32]>,
}

fn continuation_identity(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

const AUTH_MAX_BYTES: usize = 512 * 1024;

fn auth_request(req: HttpRequest) -> HttpRequest {
    req.redirects(RedirectPolicy::None)
        .global_timeout(Duration::from_secs(15))
        .max_body_bytes(AUTH_MAX_BYTES)
}

async fn send_auth(req: HttpRequest) -> Result<(HttpResponseHead, Vec<u8>), HttpError> {
    http_port::send_bytes(auth_request(req)).await
}

fn string(value: &Value, key: &str) -> Result<String> {
    value[key]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .with_context(|| format!("provider response has no {key}"))
}

fn console_verification_url(server: &str, value: &Value) -> Result<String> {
    let mut base = Url::parse(server).context("invalid OpenCode Console URL")?;
    ensure!(
        matches!(base.scheme(), "http" | "https")
            && base.username().is_empty()
            && base.password().is_none(),
        "invalid OpenCode Console origin"
    );
    // The Console endpoint is a directory for relative links, not the page
    // to replace. A root-relative reference still replaces the entire path.
    if !base.path().ends_with('/') {
        base.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("invalid OpenCode Console path"))?
            .push("");
    }
    let resolve = |key: &str| {
        let reference = value[key].as_str().filter(|s| !s.trim().is_empty())?;
        let url = base.join(reference).ok()?;
        (url.origin() == base.origin()
            && url.scheme() == base.scheme()
            && url.username().is_empty()
            && url.password().is_none())
        .then_some(url)
    };
    Ok(resolve("verification_uri_complete")
        .or_else(|| resolve("verification_uri"))
        .map_or_else(|| base.join("device"), Ok)?
        .into())
}

pub async fn start_device_async(kind: ProviderKind) -> Result<DeviceChallenge> {
    match kind {
        ProviderKind::GithubCopilot => {
            let req = HttpRequest::post(
                copilot_transport("https://github.com/login/device/code").as_ref(),
            )
            .header("Accept", "application/json")
            .form_body(&[("client_id", GITHUB_CLIENT_ID), ("scope", "read:user")]);
            let (head, bytes) = send_auth(req).await?;
            ensure!(
                head.is_success(),
                "GitHub device request returned HTTP {}",
                head.status
            );
            let value: Value = serde_json::from_slice(&bytes)?;
            Ok(DeviceChallenge {
                id: string(&value, "device_code")?,
                user_code: string(&value, "user_code")?,
                verification_url: "https://github.com/login/device".into(),
                expires_at_ms: now_ms().saturating_add(
                    value["expires_in"]
                        .as_i64()
                        .unwrap_or(900)
                        .saturating_mul(1000),
                ),
                interval_secs: min_poll_interval(value["interval"].as_u64().unwrap_or(5)),
                next_poll_at_ms: 0,
            })
        }
        ProviderKind::Codex => {
            let issuer = endpoint_env("DL_CODEX_ISSUER", CODEX_ISSUER);
            let req = HttpRequest::post(format!("{issuer}/api/accounts/deviceauth/usercode"))
                .json_body(&serde_json::json!({"client_id": CODEX_CLIENT_ID}))?;
            let (_, bytes) = send_auth(req).await?;
            let value: Value = serde_json::from_slice(&bytes)?;
            Ok(DeviceChallenge {
                id: string(&value, "device_auth_id")?,
                user_code: string(&value, "user_code")?,
                verification_url: format!("{issuer}/codex/device"),
                expires_at_ms: now_ms().saturating_add(15 * 60 * 1000),
                interval_secs: min_poll_interval(
                    value["interval"]
                        .as_u64()
                        .or_else(|| value["interval"].as_str()?.parse().ok())
                        .unwrap_or(5),
                ),
                next_poll_at_ms: 0,
            })
        }
        ProviderKind::OpenCodeZen | ProviderKind::OpenCodeGo => {
            let server = endpoint_env("DL_OPENCODE_SERVER", OPENCODE_SERVER);
            let req =
                HttpRequest::post(format!("{}/auth/device/code", server.trim_end_matches('/')))
                    .json_body(&serde_json::json!({"client_id": OPENCODE_CLIENT_ID}))?;
            let (_, bytes) = send_auth(req).await?;
            let value: Value = serde_json::from_slice(&bytes)?;
            Ok(DeviceChallenge {
                id: string(&value, "device_code")?,
                user_code: string(&value, "user_code")?,
                verification_url: console_verification_url(&server, &value)?,
                expires_at_ms: now_ms()
                    .saturating_add(value["expires_in"].as_i64().unwrap_or(600) * 1000),
                interval_secs: min_poll_interval(value["interval"].as_u64().unwrap_or(5)),
                next_poll_at_ms: 0,
            })
        }
        _ => bail!("provider does not support device authentication"),
    }
}

pub fn start_device(kind: ProviderKind) -> Result<DeviceChallenge> {
    #[cfg(not(target_family = "wasm"))]
    {
        crate::spawn_port::block_on_native(start_device_async(kind))
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = kind;
        bail!("Synchronous device authentication is unavailable on WASM; use start_device_async")
    }
}

pub async fn poll_device_async(
    kind: ProviderKind,
    challenge: &DeviceChallenge,
) -> Result<(PollState, Option<Credential>)> {
    match kind {
        ProviderKind::GithubCopilot => {
            let req = HttpRequest::post(
                copilot_transport("https://github.com/login/oauth/access_token").as_ref(),
            )
            .header("Accept", "application/json")
            .form_body(&[
                ("client_id", GITHUB_CLIENT_ID),
                ("device_code", challenge.id.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ]);
            let (head, bytes) = send_auth(req).await?;
            let value: Value = serde_json::from_slice(&bytes)?;
            if value.get("access_token").is_some() {
                ensure!(
                    head.is_success(),
                    "GitHub token request returned HTTP {}",
                    head.status
                );
                let token = string(&value, "access_token")?;
                return Ok((
                    PollState::Ready,
                    Some(Credential {
                        access_token: token,
                        id_token: None,
                        refresh_token: String::new(),
                        expires_at_ms: 0,
                        account_id: None,
                        subject: None,
                        server: None,
                        org_id: None,
                    }),
                ));
            }
            let state = poll_error(&value);
            ensure!(
                state != PollState::Failed,
                "Invalid GitHub device token response (HTTP {})",
                head.status
            );
            Ok((state, None))
        }
        ProviderKind::Codex => {
            let issuer = endpoint_env("DL_CODEX_ISSUER", CODEX_ISSUER);
            let req = HttpRequest::post(format!("{issuer}/api/accounts/deviceauth/token"))
                .json_body(&serde_json::json!({
                    "device_auth_id": challenge.id,
                    "user_code": challenge.user_code
                }))?;
            let (_, bytes) = match send_auth(req).await {
                Ok(response) => response,
                Err(_) => return Ok((PollState::Pending, None)),
            };
            let value: Value = serde_json::from_slice(&bytes)?;
            if value.get("authorization_code").is_none() {
                return Ok((poll_error(&value), None));
            }
            let code = string(&value, "authorization_code")?;
            let verifier = string(&value, "code_verifier")?;
            let redirect_uri = format!("{issuer}/deviceauth/callback");
            let token_req = HttpRequest::post(format!("{issuer}/oauth/token")).form_body(&[
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("client_id", CODEX_CLIENT_ID),
                ("code_verifier", verifier.as_str()),
            ]);
            let (_, token_bytes) = send_auth(token_req).await?;
            let value: Value = serde_json::from_slice(&token_bytes)?;
            Ok((
                PollState::Ready,
                Some(Credential {
                    id_token: Some(string(&value, "id_token")?),
                    access_token: string(&value, "access_token")?,
                    refresh_token: string(&value, "refresh_token")?,
                    expires_at_ms: 0,
                    account_id: None,
                    subject: None,
                    server: None,
                    org_id: None,
                }),
            ))
        }
        ProviderKind::OpenCodeZen | ProviderKind::OpenCodeGo => {
            let server = endpoint_env("DL_OPENCODE_SERVER", OPENCODE_SERVER);
            let req = HttpRequest::post(format!("{server}/auth/device/token")).json_body(
                &serde_json::json!({
                    "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                    "device_code": challenge.id,
                    "client_id": OPENCODE_CLIENT_ID,
                }),
            )?;
            let (_, bytes) = match send_auth(req).await {
                Ok(response) => response,
                Err(_) => return Ok((PollState::Pending, None)),
            };
            let value: Value = serde_json::from_slice(&bytes)?;
            if let Some(token) = value["access_token"].as_str() {
                return Ok((
                    PollState::Ready,
                    Some(Credential {
                        id_token: None,
                        access_token: token.to_owned(),
                        refresh_token: value["refresh_token"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        expires_at_ms: now_ms()
                            .saturating_add(value["expires_in"].as_i64().unwrap_or(0) * 1000),
                        account_id: None,
                        subject: None,
                        server: Some(server),
                        org_id: None,
                    }),
                ));
            }
            Ok((poll_error(&value), None))
        }
        _ => bail!("provider does not support device authentication"),
    }
}

pub fn poll_device(
    kind: ProviderKind,
    challenge: &DeviceChallenge,
) -> Result<(PollState, Option<Credential>)> {
    #[cfg(not(target_family = "wasm"))]
    {
        crate::spawn_port::block_on_native(poll_device_async(kind, challenge))
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = (kind, challenge);
        bail!("Synchronous device polling is unavailable on WASM; use poll_device_async")
    }
}

fn poll_error(value: &Value) -> PollState {
    match value["error"].as_str() {
        Some("authorization_pending") => PollState::Pending,
        Some("slow_down") => PollState::SlowDown,
        Some("access_denied") => PollState::Denied,
        Some("expired_token") => PollState::Expired,
        _ => PollState::Failed,
    }
}

fn expiry_from_value(value: &Value) -> i64 {
    value["expires_in"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .map_or(0, |seconds| {
            now_ms().saturating_add(seconds.saturating_mul(1000))
        })
}

async fn refresh_credential(
    kind: ProviderKind,
    stored: &StoredCredential,
) -> Result<StoredCredential> {
    ensure!(
        !stored.external_refresh,
        "external credentials are never refreshed by DL"
    );
    ensure!(
        !stored.credential.refresh_token.trim().is_empty(),
        "credential has expired without a refresh token"
    );
    let value: Value = match kind {
        ProviderKind::Codex => {
            let req = HttpRequest::post(endpoint_env("DL_CODEX_REFRESH_URL", CODEX_REFRESH_URL))
                .json_body(&serde_json::json!({
                    "client_id": CODEX_CLIENT_ID,
                    "grant_type": "refresh_token",
                    "refresh_token": stored.credential.refresh_token,
                }))?;
            let (_, bytes) = send_auth(req).await?;
            serde_json::from_slice(&bytes)?
        }
        ProviderKind::OpenCodeZen | ProviderKind::OpenCodeGo => {
            let default_server = endpoint_env("DL_OPENCODE_SERVER", OPENCODE_SERVER);
            let server = stored
                .credential
                .server
                .as_deref()
                .unwrap_or(&default_server);
            let req = HttpRequest::post(format!("{server}/auth/device/token")).json_body(
                &serde_json::json!({
                    "grant_type": "refresh_token",
                    "refresh_token": stored.credential.refresh_token,
                    "client_id": OPENCODE_CLIENT_ID,
                }),
            )?;
            let (_, bytes) = send_auth(req).await?;
            serde_json::from_slice(&bytes)?
        }
        _ => bail!("provider does not support refresh"),
    };
    let credential = Credential {
        access_token: string(&value, "access_token")?,
        id_token: value["id_token"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| stored.credential.id_token.clone()),
        refresh_token: value["refresh_token"]
            .as_str()
            .unwrap_or(&stored.credential.refresh_token)
            .to_owned(),
        expires_at_ms: expiry_from_value(&value),
        account_id: stored.credential.account_id.clone(),
        subject: stored.credential.subject.clone(),
        server: stored.credential.server.clone(),
        org_id: stored.credential.org_id.clone(),
    };
    Ok(StoredCredential {
        credential,
        ..stored.clone()
    })
}

async fn ensure_opencode_org(credential: &mut Credential, diagnostic: bool) -> Result<()> {
    if credential
        .org_id
        .as_deref()
        .is_some_and(|id| !id.trim().is_empty())
    {
        return Ok(());
    }
    let default_server = endpoint_env("DL_OPENCODE_SERVER", OPENCODE_SERVER);
    let server = credential.server.as_deref().unwrap_or(&default_server);
    let req = HttpRequest::get(format!("{server}/api/orgs")).header(
        "Authorization",
        format!("Bearer {}", credential.access_token),
    );
    let (head, bytes) = send_auth(req).await?;
    if !head.is_success() {
        if diagnostic {
            let error = crate::provider_probe::http_error(head.status, &bytes);
            bail!(
                "{}",
                crate::provider_probe::redact_secrets(
                    error.to_string(),
                    &[&credential.access_token, &credential.refresh_token]
                )
            );
        }
        bail!("OpenCode workspace lookup returned HTTP {}", head.status);
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    credential.org_id = value
        .as_array()
        .and_then(|items| items.first())
        .and_then(|item| item["id"].as_str())
        .map(str::to_owned);
    ensure!(
        credential.org_id.is_some(),
        "OpenCode account has no available workspace"
    );
    Ok(())
}

fn copilot_session_base(token: &str) -> Result<String> {
    let mut endpoints = token.split(';').filter_map(|part| {
        let (key, value) = part.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("proxy-ep")
            .then_some(value.trim())
    });
    let Some(endpoint) = endpoints.next() else {
        return Ok(COPILOT_DEFAULT_BASE.into());
    };
    ensure!(
        !endpoint.is_empty() && endpoints.next().is_none(),
        "Invalid Copilot session endpoint"
    );
    let parsed = if endpoint.contains("://") {
        Url::parse(endpoint)
    } else {
        Url::parse(&format!("https://{endpoint}"))
    }
    .ok()
    .context("Invalid Copilot session endpoint")?;
    ensure!(
        parsed.scheme() == "https"
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.port().is_none()
            && parsed.path() == "/"
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "Invalid Copilot session endpoint"
    );
    let host = parsed
        .domain()
        .context("Invalid Copilot session endpoint")?;
    let host = host
        .strip_prefix("proxy.")
        .map_or_else(|| host.to_owned(), |rest| format!("api.{rest}"));
    match host.as_str() {
        "api.githubcopilot.com"
        | "api.individual.githubcopilot.com"
        | "api.business.githubcopilot.com"
        | "api.enterprise.githubcopilot.com" => Ok(format!("https://{host}")),
        _ => bail!("Unrecognized Copilot session endpoint"),
    }
}

async fn exchange_copilot_session(github_token: &str) -> Result<ResolvedAuth> {
    let req = HttpRequest::get(copilot_transport(COPILOT_EXCHANGE_URL).as_ref())
        .header("Authorization", format!("Bearer {github_token}"))
        .header("Accept", "application/json")
        .header("User-Agent", COPILOT_USER_AGENT)
        .header("Editor-Version", COPILOT_EDITOR_VERSION)
        .header("X-Github-Api-Version", COPILOT_API_VERSION);
    let (head, bytes) = send_auth(req).await?;
    if !head.is_success() {
        return Err(AuthHttpStatusError(head.status)).context("Copilot token exchange");
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    let token = string(&value, "token")?;
    ensure!(
        token != github_token,
        "Copilot token exchange did not return a distinct session token"
    );
    if let Some(expires) = value["expires_at"].as_i64() {
        ensure!(
            expires.saturating_mul(1000) > now_ms(),
            "Copilot token exchange returned an expired session"
        );
    }
    let base_url = copilot_session_base(&token)?;
    Ok(ResolvedAuth {
        token: Some(token),
        base_url: Some(base_url),
        continuation_identity: Some(continuation_identity(github_token.as_bytes())),
        headers: vec![
            ("User-Agent".into(), COPILOT_USER_AGENT.into()),
            ("Editor-Version".into(), COPILOT_EDITOR_VERSION.into()),
            ("X-Github-Api-Version".into(), COPILOT_API_VERSION.into()),
        ],
    })
}

pub(crate) async fn resolve_request_auth_async(
    provider: &Provider,
    oauth: Option<&OAuthBinding>,
) -> Result<ResolvedAuth> {
    resolve_auth_async(provider, oauth, true).await
}

pub(crate) async fn resolve_probe_auth_async(
    provider: &Provider,
    oauth: Option<&OAuthBinding>,
) -> Result<ResolvedAuth> {
    resolve_auth_async(provider, oauth, false).await
}

async fn resolve_auth_async(
    provider: &Provider,
    oauth: Option<&OAuthBinding>,
    for_request: bool,
) -> Result<ResolvedAuth> {
    match provider {
        Provider::Openai { api_key, .. }
        | Provider::OpenaiCompatible { api_key, .. }
        | Provider::AnthropicCompatible { api_key, .. }
        | Provider::GeminiCompatible { api_key, .. } => Ok(ResolvedAuth {
            token: (!api_key.trim().is_empty()).then(|| api_key.clone()),
            base_url: None,
            headers: vec![],
            continuation_identity: None,
        }),
        Provider::GithubCopilot {
            github_token,
            auth_file,
        } if oauth.is_none() && auth_file.is_empty() && !github_token.trim().is_empty() => {
            exchange_copilot_session(github_token).await
        }
        Provider::Codex {
            api_key: Some(api_key),
            base_url,
            ..
        } => Ok(ResolvedAuth {
            token: Some(api_key.clone()),
            continuation_identity: None,
            base_url: Some(
                base_url
                    .clone()
                    .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            ),
            headers: vec![
                ("originator".into(), "codex_cli_rs".into()),
                ("version".into(), "0.162.0".into()),
            ],
        }),
        Provider::OpenCodeZen { .. } if oauth.is_none() => Ok(ResolvedAuth {
            token: None,
            base_url: Some(provider.base_url()),
            headers: vec![],
            continuation_identity: None,
        }),
        Provider::GithubCopilot { .. } | Provider::Codex { .. } | Provider::OpenCodeGo { .. } => {
            oauth
                .context("Sign in before using this provider")?
                .resolve_async(provider, for_request)
                .await
        }
        Provider::OpenCodeZen { .. } => {
            oauth
                .context("Sign in before using this provider")?
                .resolve_async(provider, for_request)
                .await
        }
    }
}

async fn resolve_oauth(
    provider: &Provider,
    mut stored: StoredCredential,
    for_request: bool,
    mut commit: impl FnMut(StoredCredential) -> Result<()>,
) -> Result<ResolvedAuth> {
    let kind = provider.kind();
    ensure!(
        !stored.credential.access_token.trim().is_empty(),
        "credential has no access token"
    );
    if kind == ProviderKind::GithubCopilot {
        ensure!(
            usable_for_probe(&stored.credential),
            "Sign in again to use GitHub Copilot"
        );
        return exchange_copilot_session(&stored.credential.access_token).await;
    }
    if for_request && refresh_due(stored.credential.expires_at_ms, now_ms()) {
        stored = refresh_credential(kind, &stored).await?;
        commit(stored.clone())?;
    }
    ensure!(
        for_request || usable_for_probe(&stored.credential),
        "Sign in before testing this provider"
    );
    let (base_url, headers) = if kind == ProviderKind::Codex {
        let mut headers = vec![
            ("originator".into(), "codex_cli_rs".into()),
            ("version".into(), "0.162.0".into()),
        ];
        // Use the account field of the same resolved credential as the bearer.
        if let Some(account) = stored.credential.account_id.as_deref().filter(|account| {
            (1..=256).contains(&account.len()) && account.bytes().all(|b| b.is_ascii_graphic())
        }) {
            headers.push((CODEX_ACCOUNT_HEADER.into(), account.into()));
        }
        (CODEX_DEFAULT_BASE_URL.into(), headers)
    } else {
        if !for_request {
            stored.credential.server = Some(OPENCODE_SERVER.into());
        }
        let before = stored.credential.org_id.clone();
        ensure_opencode_org(&mut stored.credential, !for_request).await?;
        if for_request && before != stored.credential.org_id {
            commit(stored.clone())?;
        }
        (
            provider.base_url(),
            stored
                .credential
                .org_id
                .map(|org| vec![("x-opencode-org-id".into(), org)])
                .unwrap_or_default(),
        )
    };
    let identity = stored
        .credential
        .subject
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|subject| {
            serde_json::to_vec(&(
                subject,
                &stored.credential.account_id,
                &stored.credential.server,
            ))
            .map(|bytes| continuation_identity(&bytes))
        })
        .transpose()?;
    Ok(ResolvedAuth {
        token: Some(stored.credential.access_token),
        base_url: Some(base_url),
        headers,
        continuation_identity: identity,
    })
}

fn usable_for_probe(credential: &Credential) -> bool {
    !credential.access_token.trim().is_empty()
        && (credential.expires_at_ms <= 0 || now_ms() < credential.expires_at_ms)
}

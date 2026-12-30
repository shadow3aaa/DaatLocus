//! Host-local Session connections: the backend keeps routes in memory only, so
//! the app stores their settings in its data directory and the credentials in
//! the system keychain (or WebCrypto vault on WASM), and reapplies both whenever
//! the writer activates.
use anyhow::{Context, Result};
use dl_backend::{Actor, Backend, DeviceSecretStore};
use serde::{Deserialize, Serialize};
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::{collections::BTreeMap, path::PathBuf, sync::Mutex, time::Duration};
use tessera_ui::time::{Instant, SystemTime, UNIX_EPOCH};

const FILE: &str = "connections.json";
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
const KEYCHAIN: &str = "DaatLocus";

// Ignore retired connection fields in older files.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct SessionConnections {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github: Option<GithubRoute>,
}

/// One github.com repository per Session, resolved to its numeric ID once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GithubRoute {
    pub owner: String,
    pub repo: String,
    pub repository: u64,
    pub token: bool,
}

const GITHUB_API: &str = "https://api.github.com";
// Public client ID for the Daat Locus Desktop OAuth App, not a credential.
const GITHUB_CLIENT_ID: &str = "Ov23liFFwU4b8UeEtSK1";
pub(crate) const GITHUB_VERIFY_URL: &str = "https://github.com/login/device";
const GITHUB_INSTANCE: u64 = 1;
pub(crate) const GITHUB_CONNECTION: u64 = 1;

#[derive(Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
enum LegacyMcpRoute {
    Stdio { program: String, args: Vec<String> },
    Http { endpoint: String, token: bool },
}

#[derive(Clone, Copy)]
pub(crate) enum Secret {
    Mcp,
    Github,
}

impl Secret {
    fn name(self) -> &'static str {
        match self {
            Self::Mcp => "mcp",
            Self::Github => "github",
        }
    }
}

pub(crate) fn open_external_url(url: &str) -> Result<()> {
    #[cfg(not(target_family = "wasm"))]
    {
        open::that_detached(url)?;
        Ok(())
    }
    #[cfg(target_family = "wasm")]
    {
        let window = web_sys::window().context("Browser window is unavailable")?;
        window
            .open_with_url_and_target(url, "_blank")
            .map_err(|err| anyhow::anyhow!("Could not open URL in browser: {err:?}"))?;
        Ok(())
    }
}

#[cfg(not(target_family = "wasm"))]
fn file() -> Result<Option<PathBuf>> {
    Ok(crate::host::data_dir()?.map(|dir| dir.join(FILE)))
}

pub(crate) fn load() -> Result<BTreeMap<Actor, SessionConnections>> {
    #[cfg(not(target_family = "wasm"))]
    {
        let Some(path) = file()? else {
            return Ok(BTreeMap::new());
        };
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Invalid connections.json"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(target_family = "wasm")]
    {
        match dl_backend::web_vfs::read_config_file(FILE) {
            Some(bytes) => serde_json::from_slice(&bytes).context("Invalid connections.json"),
            None => Ok(BTreeMap::new()),
        }
    }
}

fn account(_core: Actor, kind: Secret) -> String {
    format!("global-{}", kind.name())
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn entry(core: Actor, kind: Secret) -> Result<keyring::Entry> {
    Ok(keyring::Entry::new(KEYCHAIN, &account(core, kind))?)
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn secret(core: Actor, kind: Secret) -> Result<Option<String>> {
    match entry(core, kind)?.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn put_secret(core: Actor, kind: Secret, value: Option<&str>) -> Result<()> {
    let entry = entry(core, kind)?;
    match value {
        Some(value) => entry.set_password(value)?,
        None => match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(error) => return Err(error.into()),
        },
    }
    Ok(())
}

#[cfg(target_family = "wasm")]
fn secret(core: Actor, kind: Secret) -> Result<Option<String>> {
    let domain = match kind {
        Secret::Mcp => crate::web_secrets::SecretDomain::Mcp,
        Secret::Github => crate::web_secrets::SecretDomain::Github,
    };
    crate::web_secrets::get(domain, &account(core, kind))
}

#[cfg(target_family = "wasm")]
fn put_secret(core: Actor, kind: Secret, value: Option<&str>) -> Result<()> {
    let domain = match kind {
        Secret::Mcp => crate::web_secrets::SecretDomain::Mcp,
        Secret::Github => crate::web_secrets::SecretDomain::Github,
    };
    crate::web_secrets::put(domain, &account(core, kind), value)
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    target_os = "linux",
    target_family = "wasm"
)))]
fn secret(_: Actor, _: Secret) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    target_os = "linux",
    target_family = "wasm"
)))]
fn put_secret(_: Actor, _: Secret, _: Option<&str>) -> Result<()> {
    anyhow::bail!("No system keychain on this platform")
}

// ---------------------------------------------------------------- DeviceSecretStore

fn encode_seed_hex(seed: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in seed {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_seed_hex(encoded: &str) -> Result<[u8; 32]> {
    let trimmed = encoded.trim();
    anyhow::ensure!(
        trimmed.len() == 64,
        "Device signing seed must be 64 hex characters"
    );
    let mut out = [0u8; 32];
    for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
        let hi = (chunk[0] as char)
            .to_digit(16)
            .context("Invalid hex digit in device signing seed")?;
        let lo = (chunk[1] as char)
            .to_digit(16)
            .context("Invalid hex digit in device signing seed")?;
        out[idx] = ((hi << 4) | lo) as u8;
    }
    Ok(out)
}

#[derive(Default)]
struct MemoryDeviceSecrets {
    seed: Mutex<Option<[u8; 32]>>,
}

impl DeviceSecretStore for MemoryDeviceSecrets {
    fn load_signing_seed(&self) -> Result<Option<[u8; 32]>> {
        Ok(*self.seed.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn save_signing_seed(&self, seed: &[u8; 32]) -> Result<()> {
        *self.seed.lock().unwrap_or_else(|e| e.into_inner()) = Some(*seed);
        Ok(())
    }
}

#[cfg(not(target_family = "wasm"))]
fn read_seed_file(path: &Path) -> Result<Option<[u8; 32]>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            if bytes.len() == 32 {
                let mut out = [0u8; 32];
                out.copy_from_slice(&bytes);
                Ok(Some(out))
            } else {
                let text = String::from_utf8(bytes).context("Corrupt device key file")?;
                Ok(Some(decode_seed_hex(&text)?))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

#[cfg(not(target_family = "wasm"))]
fn write_seed_file(path: &Path, seed: &[u8; 32]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let hex = encode_seed_hex(seed);
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(hex.as_bytes())?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, hex.as_bytes())?;
    }
    Ok(())
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
struct DesktopDeviceSecrets {
    account: String,
    fallback_file: PathBuf,
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
impl DesktopDeviceSecrets {
    fn new(dir: PathBuf) -> Self {
        // Derive a deterministic account slug per data directory so separate
        // DL_DATA_DIR profiles never overwrite one another's Ed25519 identity.
        let mut fnv: u64 = 0xcbf29ce484222325;
        for &byte in dir.to_string_lossy().as_bytes() {
            fnv ^= u64::from(byte);
            fnv = fnv.wrapping_mul(0x100000001b3);
        }
        Self {
            account: format!("device-signing-seed-{fnv:016x}"),
            fallback_file: dir.join("device_identity.key"),
        }
    }
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
impl DeviceSecretStore for DesktopDeviceSecrets {
    fn load_signing_seed(&self) -> Result<Option<[u8; 32]>> {
        if let Ok(entry) = keyring::Entry::new(KEYCHAIN, &self.account) {
            match entry.get_password() {
                Ok(saved) => return Ok(Some(decode_seed_hex(&saved)?)),
                Err(keyring::Error::NoEntry) => return read_seed_file(&self.fallback_file),
                Err(_) => {}
            }
        }
        read_seed_file(&self.fallback_file)
    }

    fn save_signing_seed(&self, seed: &[u8; 32]) -> Result<()> {
        let hex = encode_seed_hex(seed);
        if let Ok(entry) = keyring::Entry::new(KEYCHAIN, &self.account)
            && entry.set_password(&hex).is_ok()
        {
            return Ok(());
        }
        write_seed_file(&self.fallback_file, seed)
    }
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    target_os = "linux",
    target_family = "wasm"
)))]
struct AndroidFileDeviceSecrets {
    file: PathBuf,
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    target_os = "linux",
    target_family = "wasm"
)))]
impl DeviceSecretStore for AndroidFileDeviceSecrets {
    fn load_signing_seed(&self) -> Result<Option<[u8; 32]>> {
        read_seed_file(&self.file)
    }

    fn save_signing_seed(&self, seed: &[u8; 32]) -> Result<()> {
        write_seed_file(&self.file, seed)
    }
}

#[cfg(target_family = "wasm")]
struct WebDeviceSecrets;

#[cfg(target_family = "wasm")]
impl DeviceSecretStore for WebDeviceSecrets {
    fn load_signing_seed(&self) -> Result<Option<[u8; 32]>> {
        match crate::web_secrets::device_secret("local-signing-seed")? {
            Some(saved) => Ok(Some(decode_seed_hex(&saved)?)),
            None => Ok(None),
        }
    }

    fn save_signing_seed(&self, seed: &[u8; 32]) -> Result<()> {
        let hex = encode_seed_hex(seed);
        crate::web_secrets::set_device_secret("local-signing-seed", Some(&hex))
    }
}

pub(crate) fn device_secret_store(
    data_dir: Option<PathBuf>,
    in_memory: bool,
) -> Box<dyn DeviceSecretStore> {
    if in_memory {
        return Box::new(MemoryDeviceSecrets::default());
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = data_dir;
        Box::new(WebDeviceSecrets)
    }
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    {
        match data_dir {
            Some(dir) => Box::new(DesktopDeviceSecrets::new(dir)),
            None => Box::new(MemoryDeviceSecrets::default()),
        }
    }
    #[cfg(not(any(
        windows,
        target_os = "macos",
        target_os = "linux",
        target_family = "wasm"
    )))]
    {
        match data_dir {
            Some(dir) => Box::new(AndroidFileDeviceSecrets {
                file: dir.join("device_identity.key"),
            }),
            None => Box::new(MemoryDeviceSecrets::default()),
        }
    }
}

/// A secret field left empty keeps the stored value; `Some("")` is not used.
pub(crate) enum SecretEdit {
    Keep,
    Set(String),
    Clear,
}

/// Reapply every saved route to an activated writer. One failing route does
/// not prevent the others; the failures are reported to the host log.
pub(crate) fn apply_all(backend: &mut Backend) {
    backend.ensure_configured_mcp();
    if let Err(error) =
        github_token().and_then(|token| backend.set_github_account(token.as_deref()))
    {
        eprintln!("DL GitHub account: {error}");
    }
    let all = match load() {
        Ok(all) => all,
        Err(error) => {
            eprintln!("DL connections: {error:#}");
            return;
        }
    };
    let active: std::collections::BTreeSet<_> = backend
        .session_records()
        .into_iter()
        .filter(|s| s.status == dl_backend::SessionStatus::Active)
        .map(|s| s.core)
        .collect();
    for (core, routes) in all.into_iter().filter(|(core, _)| active.contains(core)) {
        let report = |what: &str, result: Result<()>| {
            if let Err(error) = result {
                eprintln!("DL connections: session {core} {what}: {error:#}");
            }
        };
        if let Some(route) = &routes.github {
            report("GitHub", connect_github(backend, core, route));
        }
    }
}

/// The app-wide MCP server, connected in every active session.
const MCP_FILE: &str = "mcp.json";
/// The MCP secret is app-wide; this placeholder core only names its account.
const APP: Actor = 0;

fn active_sessions(backend: &Backend) -> Vec<Actor> {
    backend
        .session_records()
        .into_iter()
        .filter(|s| s.status == dl_backend::SessionStatus::Active)
        .map(|s| s.core)
        .collect()
}

#[path = "mcp_settings.rs"]
pub(crate) mod mcp_settings;

/// Any session's catalog: all sessions connect the same server.
pub(crate) fn mcp_catalog(backend: &Backend) -> Option<dl_backend::McpCatalog> {
    active_sessions(backend)
        .into_iter()
        .find_map(|core| backend.mcp_catalog(core))
}

fn connect_github(backend: &mut Backend, core: Actor, route: &GithubRoute) -> Result<()> {
    // Old approved PR comment flows retain their exact route, but a legacy
    // binding is no longer an implicit event subscription.
    let Some(token) = github_token()? else {
        return Ok(());
    };
    backend.configure_github_ingress(
        core,
        GITHUB_CONNECTION,
        dl_backend::GithubIngressOptions {
            instance: GITHUB_INSTANCE,
            repository: route.repository,
            api_base: GITHUB_API.into(),
            token: Some(token),
        },
    )
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Deserialize, PartialEq, Serialize)]
pub(crate) struct GithubAuthorization {
    client_id: String,
    token: String,
    expires_at: Option<u64>,
    refresh_token: Option<String>,
    #[serde(default)]
    login: Option<String>,
}

fn github_authorization() -> Result<Option<GithubAuthorization>> {
    // Do not reuse credentials issued to a different app.
    Ok(secret(APP, Secret::Github)?
        .and_then(|saved| serde_json::from_str::<GithubAuthorization>(&saved).ok())
        .filter(|auth| auth.client_id == GITHUB_CLIENT_ID))
}

fn github_token() -> Result<Option<String>> {
    Ok(github_authorization()?
        .filter(|auth| auth.expires_at.is_none_or(|end| unix_seconds() < end))
        .map(|auth| auth.token))
}

/// Whether a current GitHub authorization is stored.
pub(crate) fn github_signed_in() -> bool {
    github_token().ok().flatten().is_some()
}

pub(crate) fn github_login() -> Option<String> {
    github_authorization()
        .ok()
        .flatten()
        .and_then(|auth| auth.login)
}

/// Replace the keychain credential and rebind active routes to it immediately.
pub(crate) fn set_github_authorization(
    backend: &mut Backend,
    auth: Option<&GithubAuthorization>,
) -> Result<()> {
    let routes = load()?;
    let encoded = auth.map(serde_json::to_string).transpose()?;
    put_secret(APP, Secret::Github, encoded.as_deref())?;
    let token = github_token()?;
    backend.set_github_account(token.as_deref())?;
    for core in active_sessions(backend) {
        if let Some(route) = routes.get(&core).and_then(|routes| routes.github.as_ref()) {
            backend.disconnect_github_ingress(core, GITHUB_CONNECTION);
            if let Err(error) = connect_github(backend, core, route) {
                eprintln!("DL connections: session {core} GitHub: {error:#}");
            }
        }
    }
    Ok(())
}

/// GitHub OAuth device-code sign-in, with no browser callback or app installation.
#[allow(dead_code)]
pub(crate) struct DeviceCode {
    pub user_code: String,
    device_code: String,
    interval: Duration,
    deadline: Instant,
}

#[cfg(not(target_family = "wasm"))]
pub(crate) struct GithubRefresh {
    previous: GithubAuthorization,
    next: Option<GithubAuthorization>,
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn apply_github_refresh(backend: &mut Backend, refresh: GithubRefresh) -> Result<()> {
    // A sign-out or a new sign-in while the request was running wins.
    if github_authorization()?.as_ref() == Some(&refresh.previous) {
        set_github_authorization(backend, refresh.next.as_ref())?;
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
fn github_client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .max_redirects(0)
        .build()
        .into()
}

#[cfg(not(target_family = "wasm"))]
fn github_login_request(path: &'static str, form: &[(&str, &str)]) -> Result<serde_json::Value> {
    Ok(github_client()
        .post(path)
        .header("Accept", "application/json")
        .send_form(form.iter().copied())?
        .body_mut()
        .read_json()?)
}

fn github_token_response(body: &serde_json::Value) -> Result<GithubAuthorization> {
    let token = body["access_token"]
        .as_str()
        .context("GitHub did not return an access token")?;
    let valid = |token: &str, prefix| {
        token.strip_prefix(prefix).is_some_and(|s| {
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    };
    anyhow::ensure!(valid(token, "gho_"), "Expected a GitHub OAuth user token");
    anyhow::ensure!(
        body["scope"]
            .as_str()
            .is_some_and(|scopes| scopes.split(',').any(|scope| scope.trim() == "repo")),
        "GitHub did not grant repository access"
    );
    Ok(GithubAuthorization {
        client_id: GITHUB_CLIENT_ID.into(),
        token: token.into(),
        expires_at: body["expires_in"]
            .as_u64()
            .map(|seconds| unix_seconds().saturating_add(seconds)),
        refresh_token: body["refresh_token"]
            .as_str()
            .filter(|token| valid(token, "ghr_"))
            .map(str::to_owned),
        login: None,
    })
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn identify_github(mut auth: GithubAuthorization) -> Result<GithubAuthorization> {
    let user: serde_json::Value = github_client()
        .get("https://api.github.com/user")
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "Daat-Locus")
        .header("authorization", format!("Bearer {}", auth.token))
        .call()?
        .body_mut()
        .read_json()?;
    auth.login = Some(
        user["login"]
            .as_str()
            .filter(|login| !login.is_empty())
            .context("GitHub did not return an account")?
            .to_owned(),
    );
    Ok(auth)
}

/// Run off the backend thread. Refresh shortly before expiry; a transient
/// error leaves the current credential in place for a later attempt.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn refresh_github_token() -> Result<Option<GithubRefresh>> {
    let Some(previous) = github_authorization()? else {
        return Ok(None);
    };
    if previous
        .expires_at
        .is_none_or(|end| end > unix_seconds().saturating_add(600))
    {
        return Ok(None);
    }
    let Some(refresh_token) = previous.refresh_token.as_deref() else {
        return Ok(None);
    };
    let body = github_login_request(
        "https://github.com/login/oauth/access_token",
        &[
            ("client_id", GITHUB_CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ],
    )?;
    let next = if body["error"].as_str() == Some("bad_refresh_token") {
        None
    } else {
        let mut next = github_token_response(&body)?;
        next.login.clone_from(&previous.login);
        Some(next)
    };
    Ok(Some(GithubRefresh { previous, next }))
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn github_device_start() -> Result<DeviceCode> {
    let started = Instant::now();
    // GitHub presents these scopes for consent. Existing OAuth tokens retain
    // their previous scopes until the user signs in again.
    const SCOPES: &str = "repo workflow gist admin:org admin:org_hook project notifications user admin:public_key admin:gpg_key admin:ssh_signing_key delete_repo";
    let body = github_login_request(
        "https://github.com/login/device/code",
        &[("client_id", GITHUB_CLIENT_ID), ("scope", SCOPES)],
    )?;
    let verification_uri = body["verification_uri"]
        .as_str()
        .context("No verification URI")?;
    anyhow::ensure!(
        verification_uri == GITHUB_VERIFY_URL,
        "Unexpected GitHub verification URI"
    );
    let expires_in = body["expires_in"]
        .as_u64()
        .context("No device-code expiry")?;
    Ok(DeviceCode {
        user_code: body["user_code"].as_str().context("No user code")?.into(),
        device_code: body["device_code"]
            .as_str()
            .context("No device code")?
            .into(),
        interval: Duration::from_secs(body["interval"].as_u64().unwrap_or(5).max(1)),
        deadline: started
            .checked_add(Duration::from_secs(expires_in))
            .context("Invalid device-code expiry")?,
    })
}

/// Wait for authorization off the UI thread. The caller commits the result
/// only while the sign-in flow is still active.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn github_device_wait(
    code: &DeviceCode,
    keep_waiting: impl Fn() -> bool,
) -> Result<GithubAuthorization> {
    let mut interval = code.interval;
    loop {
        let remaining = code.deadline.saturating_duration_since(Instant::now());
        let next = interval.min(remaining);
        let begin = Instant::now();
        while begin.elapsed() < next {
            anyhow::ensure!(keep_waiting(), "GitHub sign-in cancelled");
            std::thread::sleep(
                next.saturating_sub(begin.elapsed())
                    .min(Duration::from_millis(250)),
            );
        }
        anyhow::ensure!(keep_waiting(), "GitHub sign-in cancelled");
        anyhow::ensure!(Instant::now() < code.deadline, "GitHub sign-in timed out");
        let body = github_login_request(
            "https://github.com/login/oauth/access_token",
            &[
                ("client_id", GITHUB_CLIENT_ID),
                ("device_code", &code.device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ],
        )?;
        if body["access_token"].is_string() {
            return github_token_response(&body);
        }
        match body["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                interval = interval.saturating_add(Duration::from_secs(5));
                if let Some(seconds) = body["interval"].as_u64() {
                    interval = interval.max(Duration::from_secs(seconds));
                }
            }
            Some(other) => anyhow::bail!("GitHub sign-in failed: {other}"),
            None => anyhow::bail!("GitHub sign-in failed"),
        }
    }
}

#[cfg(target_family = "wasm")]
async fn github_login_request_async(
    path: &'static str,
    form: &[(&str, &str)],
) -> Result<serde_json::Value> {
    let req = dl_backend::http_port::HttpRequest::post(path)
        .header("Accept", "application/json")
        .form_body(form)
        .redirects(dl_backend::http_port::RedirectPolicy::None)
        .global_timeout(Duration::from_secs(15))
        .max_body_bytes(256 * 1024);
    let (_, bytes) = dl_backend::http_port::send_bytes(req).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(target_family = "wasm")]
pub(crate) async fn identify_github_async(
    mut auth: GithubAuthorization,
) -> Result<GithubAuthorization> {
    let req = dl_backend::http_port::HttpRequest::get("https://api.github.com/user")
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "Daat-Locus")
        .header("authorization", format!("Bearer {}", auth.token))
        .redirects(dl_backend::http_port::RedirectPolicy::None)
        .global_timeout(Duration::from_secs(15))
        .max_body_bytes(256 * 1024);
    let (_, bytes) = dl_backend::http_port::send_bytes(req).await?;
    let user: serde_json::Value = serde_json::from_slice(&bytes)?;
    auth.login = Some(
        user["login"]
            .as_str()
            .filter(|login| !login.is_empty())
            .context("GitHub did not return an account")?
            .to_owned(),
    );
    Ok(auth)
}

#[cfg(target_family = "wasm")]
pub(crate) async fn github_device_start_async() -> Result<DeviceCode> {
    let started = Instant::now();
    const SCOPES: &str = "repo workflow gist admin:org admin:org_hook project notifications user admin:public_key admin:gpg_key admin:ssh_signing_key delete_repo";
    let body = github_login_request_async(
        "https://github.com/login/device/code",
        &[("client_id", GITHUB_CLIENT_ID), ("scope", SCOPES)],
    )
    .await?;
    let verification_uri = body["verification_uri"]
        .as_str()
        .context("No verification URI")?;
    anyhow::ensure!(
        verification_uri == GITHUB_VERIFY_URL,
        "Unexpected GitHub verification URI"
    );
    let expires_in = body["expires_in"]
        .as_u64()
        .context("No device-code expiry")?;
    Ok(DeviceCode {
        user_code: body["user_code"].as_str().context("No user code")?.into(),
        device_code: body["device_code"]
            .as_str()
            .context("No device code")?
            .into(),
        interval: Duration::from_secs(body["interval"].as_u64().unwrap_or(5).max(1)),
        deadline: started
            .checked_add(Duration::from_secs(expires_in))
            .context("Invalid device-code expiry")?,
    })
}

#[cfg(target_family = "wasm")]
pub(crate) async fn github_device_wait_async(
    code: &DeviceCode,
    keep_waiting: impl Fn() -> bool,
) -> Result<GithubAuthorization> {
    let mut interval = code.interval;
    loop {
        let remaining = code.deadline.saturating_duration_since(Instant::now());
        let next = interval.min(remaining);
        let begin = Instant::now();
        while begin.elapsed() < next {
            anyhow::ensure!(keep_waiting(), "GitHub sign-in cancelled");
            dl_backend::sleep_async(
                next.saturating_sub(begin.elapsed())
                    .min(Duration::from_millis(250)),
            )
            .await;
        }
        anyhow::ensure!(keep_waiting(), "GitHub sign-in cancelled");
        anyhow::ensure!(Instant::now() < code.deadline, "GitHub sign-in timed out");
        let body = github_login_request_async(
            "https://github.com/login/oauth/access_token",
            &[
                ("client_id", GITHUB_CLIENT_ID),
                ("device_code", &code.device_code),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ],
        )
        .await?;
        if body["access_token"].is_string() {
            return github_token_response(&body);
        }
        match body["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                interval = interval.saturating_add(Duration::from_secs(5));
                if let Some(seconds) = body["interval"].as_u64() {
                    interval = interval.max(Duration::from_secs(seconds));
                }
            }
            Some(other) => anyhow::bail!("GitHub sign-in failed: {other}"),
            None => anyhow::bail!("GitHub sign-in failed"),
        }
    }
}

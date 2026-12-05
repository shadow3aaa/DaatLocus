//! Host-local Session connections: the backend keeps routes in memory only, so
//! the app stores their settings in its data directory and the credentials in
//! the system keychain, and reapplies both whenever the writer activates.
use anyhow::{Context, Result};
use dl_backend::{Actor, Backend};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FILE: &str = "connections.json";
const KEYCHAIN: &str = "DaatLocus";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionConnections {
    /// Superseded by the app-wide routes in `notices.json`; read only so that
    /// older files still load.
    #[serde(default, skip_serializing)]
    pub ntfy: Option<NtfyRoute>,
    #[serde(default, skip_serializing)]
    pub smtp: Option<SmtpRoute>,
    /// Superseded by the app-wide route in `mcp.json`; read only so that
    /// older files still load.
    #[serde(default, skip_serializing)]
    pub mcp: Option<McpRoute>,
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

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NtfyRoute {
    pub server: String,
    pub topic: String,
    pub token: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SmtpRoute {
    pub relay: String,
    pub port: Option<u16>,
    pub starttls: bool,
    pub sender: String,
    pub recipient: String,
    pub username: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum McpRoute {
    Stdio { program: String, args: Vec<String> },
    Http { endpoint: String, token: bool },
}

#[derive(Clone, Copy)]
pub(crate) enum Secret {
    Ntfy,
    Smtp,
    Mcp,
    Github,
}

impl Secret {
    fn name(self) -> &'static str {
        match self {
            Self::Ntfy => "ntfy",
            Self::Smtp => "smtp",
            Self::Mcp => "mcp",
            Self::Github => "github",
        }
    }
}

fn file() -> Result<Option<PathBuf>> {
    Ok(crate::host::data_dir()?.map(|dir| dir.join(FILE)))
}

pub(crate) fn load() -> Result<BTreeMap<Actor, SessionConnections>> {
    let Some(path) = file()? else {
        return Ok(BTreeMap::new());
    };
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("Invalid connections.json"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn session(core: Actor) -> SessionConnections {
    load()
        .ok()
        .and_then(|mut all| all.remove(&core))
        .unwrap_or_default()
}

fn account(_core: Actor, kind: Secret) -> String {
    match kind {
        Secret::Mcp | Secret::Ntfy | Secret::Smtp | Secret::Github => {
            format!("global-{}", kind.name())
        }
    }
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

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn secret(_: Actor, _: Secret) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn put_secret(_: Actor, _: Secret, _: Option<&str>) -> Result<()> {
    anyhow::bail!("No system keychain on this platform")
}

/// A secret field left empty keeps the stored value; `Some("")` is not used.
pub(crate) enum SecretEdit {
    Keep,
    Set(String),
    Clear,
}

fn resolve(core: Actor, kind: Secret, edit: &SecretEdit) -> Result<Option<String>> {
    Ok(match edit {
        SecretEdit::Keep => secret(core, kind)?,
        SecretEdit::Set(value) => Some(value.clone()),
        SecretEdit::Clear => None,
    })
}

fn commit_secret(core: Actor, kind: Secret, edit: &SecretEdit) -> Result<()> {
    match edit {
        SecretEdit::Keep => Ok(()),
        SecretEdit::Set(value) => put_secret(core, kind, Some(value)),
        SecretEdit::Clear => put_secret(core, kind, None),
    }
}

fn ntfy_options(route: &NtfyRoute, token: Option<String>) -> dl_backend::NtfyNoticeOptions {
    dl_backend::NtfyNoticeOptions {
        server: route.server.clone(),
        topic: route.topic.clone(),
        bearer: token,
    }
}

fn smtp_options(route: &SmtpRoute, password: Option<String>) -> dl_backend::SmtpNoticeOptions {
    dl_backend::SmtpNoticeOptions {
        relay: route.relay.clone(),
        port: route.port,
        tls: if route.starttls {
            dl_backend::SmtpTls::StartTls
        } else {
            dl_backend::SmtpTls::Implicit
        },
        sender: route.sender.clone(),
        recipient: route.recipient.clone(),
        credentials: route.username.clone().zip(password),
    }
}

fn connect_mcp(
    backend: &mut Backend,
    core: Actor,
    route: &McpRoute,
    token: Option<String>,
) -> Result<()> {
    match route {
        McpRoute::Stdio { program, args } => backend.connect_mcp_stdio(
            core,
            dl_backend::McpStdioOptions {
                program: program.into(),
                args: args.iter().map(Into::into).collect(),
            },
        ),
        McpRoute::Http { endpoint, .. } => backend.connect_mcp_http(
            core,
            dl_backend::McpHttpOptions {
                endpoint: endpoint.clone(),
                bearer: token,
            },
        ),
    }
    .map(drop)
}

/// Reapply every saved route to an activated writer. One failing route does
/// not prevent the others; the failures are reported to the host log.
pub(crate) fn apply_all(backend: &mut Backend) {
    // A reactivated writer has no peers or routes; reapply the app-wide ones.
    if let Ok(mut connected) = CONNECTED.lock() {
        connected.clear();
    }
    if let Ok(mut done) = NOTIFIED.lock() {
        done.clear();
    }
    ensure_mcp(backend);
    ensure_notices(backend);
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

/// App-wide notification routes, applied to every active session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Notices {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ntfy: Option<NtfyRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smtp: Option<SmtpRoute>,
    #[serde(default)]
    pub ntfy_paused: bool,
    #[serde(default)]
    pub smtp_paused: bool,
}

const NOTICES_FILE: &str = "notices.json";

pub(crate) fn notices() -> Notices {
    crate::host::data_dir()
        .ok()
        .flatten()
        .and_then(|dir| std::fs::read(dir.join(NOTICES_FILE)).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn store_notices(edit: impl FnOnce(&mut Notices)) -> Result<()> {
    let Some(dir) = crate::host::data_dir()? else {
        return Ok(());
    };
    let mut all = notices();
    edit(&mut all);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(NOTICES_FILE);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&all)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Sessions that already have the current app-wide notice routes.
static NOTIFIED: std::sync::Mutex<std::collections::BTreeSet<Actor>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn apply_notices(backend: &mut Backend, core: Actor, routes: &Notices) -> Result<()> {
    let ntfy = routes
        .ntfy
        .as_ref()
        .filter(|_| !routes.ntfy_paused)
        .map(|r| secret(APP, Secret::Ntfy).map(|token| ntfy_options(r, token)))
        .transpose()?;
    backend.configure_ntfy_notice(core, ntfy)?;
    let smtp = routes
        .smtp
        .as_ref()
        .filter(|_| !routes.smtp_paused)
        .map(|r| secret(APP, Secret::Smtp).map(|password| smtp_options(r, password)))
        .transpose()?;
    backend.configure_smtp_notice(core, smtp)
}

/// Give sessions created since the last call the app-wide notice routes.
pub(crate) fn ensure_notices(backend: &mut Backend) {
    let routes = notices();
    if routes == Notices::default() {
        return;
    }
    let Ok(mut done) = NOTIFIED.lock() else {
        return;
    };
    for core in active_sessions(backend) {
        if done.insert(core)
            && let Err(error) = apply_notices(backend, core, &routes)
        {
            eprintln!("DL connections: session {core} notices: {error:#}");
        }
    }
}

/// Validate on the first active session, persist, then apply everywhere.
fn set_notices(
    backend: &mut Backend,
    kind: Secret,
    edit: impl FnOnce(&mut Notices),
    secret_edit: &SecretEdit,
) -> Result<()> {
    let mut next = notices();
    edit(&mut next);
    let sessions = active_sessions(backend);
    // A secret being replaced is used before it is stored.
    let value = resolve(APP, kind, secret_edit)?;
    if let Some(&first) = sessions.first() {
        let ntfy = next
            .ntfy
            .as_ref()
            .filter(|_| !next.ntfy_paused)
            .map(|r| {
                if matches!(kind, Secret::Ntfy) {
                    Ok(ntfy_options(r, value.clone()))
                } else {
                    secret(APP, Secret::Ntfy).map(|t| ntfy_options(r, t))
                }
            })
            .transpose()?;
        backend.configure_ntfy_notice(first, ntfy)?;
        let smtp = next
            .smtp
            .as_ref()
            .filter(|_| !next.smtp_paused)
            .map(|r| {
                if matches!(kind, Secret::Smtp) {
                    Ok(smtp_options(r, value.clone()))
                } else {
                    secret(APP, Secret::Smtp).map(|p| smtp_options(r, p))
                }
            })
            .transpose()?;
        backend.configure_smtp_notice(first, smtp)?;
    }
    commit_secret(APP, kind, secret_edit)?;
    store_notices(|all| *all = next.clone())?;
    if let Ok(mut done) = NOTIFIED.lock() {
        done.clear();
    }
    // Apply to every session, including ones that lost a route.
    for core in sessions {
        if let Err(error) = apply_notices(backend, core, &next) {
            eprintln!("DL connections: session {core} notices: {error:#}");
        }
        if let Ok(mut done) = NOTIFIED.lock() {
            done.insert(core);
        }
    }
    Ok(())
}

pub(crate) fn set_ntfy(
    backend: &mut Backend,
    route: Option<(NtfyRoute, SecretEdit, bool)>,
) -> Result<()> {
    match route {
        Some((mut route, token, enabled)) => {
            route.token = resolve(APP, Secret::Ntfy, &token)?.is_some();
            set_notices(
                backend,
                Secret::Ntfy,
                |n| {
                    n.ntfy = Some(route);
                    n.ntfy_paused = !enabled;
                },
                &token,
            )
        }
        None => set_notices(
            backend,
            Secret::Ntfy,
            |n| {
                n.ntfy = None;
                n.ntfy_paused = false;
            },
            &SecretEdit::Clear,
        ),
    }
}

pub(crate) fn set_smtp(
    backend: &mut Backend,
    route: Option<(SmtpRoute, SecretEdit, bool)>,
) -> Result<()> {
    match route {
        Some((route, password, enabled)) => set_notices(
            backend,
            Secret::Smtp,
            |n| {
                n.smtp = Some(route);
                n.smtp_paused = !enabled;
            },
            &password,
        ),
        None => set_notices(
            backend,
            Secret::Smtp,
            |n| {
                n.smtp = None;
                n.smtp_paused = false;
            },
            &SecretEdit::Clear,
        ),
    }
}

/// The app-wide MCP server, connected in every active session.
const MCP_FILE: &str = "mcp.json";
/// The MCP secret is app-wide; this placeholder core only names its account.
const APP: Actor = 0;

/// Sessions connected to the current app-wide route in this process.
static CONNECTED: std::sync::Mutex<std::collections::BTreeSet<Actor>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

pub(crate) fn mcp() -> Option<McpRoute> {
    let path = crate::host::data_dir().ok()??.join(MCP_FILE);
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn store_mcp(route: Option<&McpRoute>) -> Result<()> {
    let Some(dir) = crate::host::data_dir()? else {
        return Ok(());
    };
    let path = dir.join(MCP_FILE);
    match route {
        Some(route) => {
            std::fs::create_dir_all(&dir)?;
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(route)?)?;
            std::fs::rename(tmp, path)?;
        }
        None => match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        },
    }
    Ok(())
}

fn active_sessions(backend: &Backend) -> Vec<Actor> {
    backend
        .session_records()
        .into_iter()
        .filter(|s| s.status == dl_backend::SessionStatus::Active)
        .map(|s| s.core)
        .collect()
}

/// Connect the app-wide route in active sessions that do not have it yet,
/// such as sessions created since the last call. Each session is tried
/// once per route; failures go to the host log.
pub(crate) fn ensure_mcp(backend: &mut Backend) {
    let Some(route) = mcp() else {
        return;
    };
    let Ok(mut connected) = CONNECTED.lock() else {
        return;
    };
    let token = match &route {
        McpRoute::Http { token: true, .. } => secret(APP, Secret::Mcp).ok().flatten(),
        _ => None,
    };
    for core in active_sessions(backend) {
        if connected.insert(core)
            && let Err(error) = connect_mcp(backend, core, &route, token.clone())
        {
            eprintln!("DL connections: session {core} MCP: {error:#}");
        }
    }
}

/// Apply first, then persist: a route the backend refuses is never saved.
/// The first active session validates the route; the rest follow.
pub(crate) fn set_mcp(backend: &mut Backend, route: Option<(McpRoute, SecretEdit)>) -> Result<()> {
    let sessions = active_sessions(backend);
    let mut connected = CONNECTED
        .lock()
        .map_err(|_| anyhow::anyhow!("MCP state poisoned"))?;
    for core in std::mem::take(&mut *connected) {
        backend.disconnect_mcp(core).ok();
    }
    match route {
        Some((mut route, token)) => {
            let value = match route {
                McpRoute::Http { .. } => resolve(APP, Secret::Mcp, &token)?,
                McpRoute::Stdio { .. } => None,
            };
            if let McpRoute::Http { token, .. } = &mut route {
                *token = value.is_some();
            }
            if let Some(&first) = sessions.first() {
                connect_mcp(backend, first, &route, value.clone())?;
                connected.insert(first);
            }
            if matches!(route, McpRoute::Http { .. }) {
                commit_secret(APP, Secret::Mcp, &token)?;
            } else {
                put_secret(APP, Secret::Mcp, None).ok();
            }
            store_mcp(Some(&route))?;
            drop(connected);
            ensure_mcp(backend);
            Ok(())
        }
        None => {
            put_secret(APP, Secret::Mcp, None).ok();
            store_mcp(None)
        }
    }
}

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
            webhook_secret: None,
        },
    )
}

/// The numeric ID of PR `number` in the Session's repository. Blocking.
pub(crate) fn resolve_pull(route: &GithubRoute, number: u64) -> Result<u64> {
    let token = github_token()?;
    let mut request = github_client()
        .get(&format!(
            "{GITHUB_API}/repos/{}/{}/pulls/{number}",
            route.owner, route.repo
        ))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "DaatLocus");
    if let Some(token) = token {
        request = request.header("Authorization", &format!("Bearer {token}"));
    }
    let body: serde_json::Value = request.call()?.body_mut().read_json()?;
    body["id"].as_u64().context("GitHub did not return a PR ID")
}

pub(crate) fn comment_target(
    route: &GithubRoute,
    pull: u64,
    object: u64,
) -> dl_backend::GithubCommentTarget {
    dl_backend::GithubCommentTarget {
        connection: GITHUB_CONNECTION,
        instance: GITHUB_INSTANCE,
        repository: route.repository,
        pull,
        object,
    }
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
pub(crate) struct DeviceCode {
    pub user_code: String,
    device_code: String,
    interval: Duration,
    deadline: Instant,
}

fn github_client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .max_redirects(0)
        .build()
        .into()
}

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

pub(crate) struct GithubRefresh {
    previous: GithubAuthorization,
    next: Option<GithubAuthorization>,
}

/// Run off the backend thread. Refresh shortly before expiry; a transient
/// error leaves the current credential in place for a later attempt.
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

pub(crate) fn apply_github_refresh(backend: &mut Backend, refresh: GithubRefresh) -> Result<()> {
    // A sign-out or a new sign-in while the request was running wins.
    if github_authorization()?.as_ref() == Some(&refresh.previous) {
        set_github_authorization(backend, refresh.next.as_ref())?;
    }
    Ok(())
}

pub(crate) fn github_device_start() -> Result<DeviceCode> {
    let started = Instant::now();
    let body = github_login_request(
        "https://github.com/login/device/code",
        &[("client_id", GITHUB_CLIENT_ID), ("scope", "repo")],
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

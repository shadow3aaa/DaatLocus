//! Lease-authenticated control plane. Only the authority host owns the SQLite
//! file and execution adapters; the wire never accepts raw facts or receipts.
use crate::agent_routing::{
    ActionKey, ActionStage, Channel, ConversationNotice, Decision, Notice, NoticeDelivery,
    notice_cursor_allowed,
};
use crate::device_daemon as device;
use crate::watchdog;
use crate::{
    Actor, AppConfig, Backend, ExecutionController, ExecutionLease, GithubCommentProgress,
    GithubCommentTarget, PermissionApplication, PermissionOperation, Phase, Request, Session,
    SessionBinding, store::Store,
};
use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path as RoutePath, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};
use std::{
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

pub use crate::notice::SessionNoticeOptions;

/// Private authority-host startup input. Not serialized over the wire.
pub struct HostProvision {
    pub lease: ExecutionLease,
    pub config: AppConfig,
    pub notices: Vec<SessionNoticeOptions>,
}

const PATH: &str = "/v1/execution";
const MAX_REQUEST: usize = 64 * 1024;
const MAX_RESPONSE: u64 = 1024 * 1024;
const MAX_TEXT: usize = 16 * 1024;
// Every row may contain a 16 KiB resource and a 4 KiB reason. Allow
// worst-case JSON escaping without exceeding MAX_RESPONSE.
const REVIEW_PAGE_LIMIT: u32 = 8;

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Status,
    Sessions {
        after: Option<Actor>,
    },
    NewSession,
    Submit {
        core: Actor,
        text: String,
    },
    CancelTask {
        core: Actor,
        request: Request,
    },
    Activate,
    Advance,
    WorkerPermissionReviews {
        core: Actor,
        after: u64,
        limit: u32,
    },
    ReviewWorkerPermission {
        core: Actor,
        id: u64,
        approve: bool,
    },
    SetWorkerAutoReview {
        core: Actor,
        policy_operation: PermissionOperation,
        enabled: bool,
    },
    DeleteWorker {
        core: Actor,
        worker: Actor,
    },
    ConfigureGithub {
        core: Actor,
        connection: u64,
        options: Option<crate::GithubIngressOptions>,
    },
    PollGithub {
        core: Actor,
        connection: u64,
    },
    GithubPollStatus {
        core: Actor,
        connection: u64,
    },
    SetGithubReadGrant {
        core: Actor,
        worker: Actor,
        scope: crate::GithubReadScope,
        enabled: bool,
    },
    GithubCommentHead {
        core: Actor,
    },
    ApproveGithubComment {
        core: Actor,
        key: ActionKey,
        target: GithubCommentTarget,
        text: String,
    },
    StartGithubComment {
        core: Actor,
        key: ActionKey,
    },
    AdvanceGithubComment {
        core: Actor,
        key: ActionKey,
    },
    GithubCommentStatus {
        core: Actor,
        key: ActionKey,
    },
    /// A byte-limited page can be short. For positive limits, continue from
    /// the last returned key until an empty page or an explicit oversized row.
    ConversationNotices {
        core: Actor,
        after: Option<ActionKey>,
        limit: u32,
    },
    ConfigureCalendar {
        core: Actor,
        connection: u64,
        options: Option<crate::calendar::Options>,
    },
    CalendarStatus {
        core: Actor,
        connection: u64,
    },
    ProvisionTelegram {
        core: Actor,
        chat: i64,
    },
    ProvisionPostmark {
        core: Actor,
        recipient: String,
    },
    CreateTimer {
        core: Actor,
        schedule: crate::timer::Schedule,
    },
    CancelTimer {
        core: Actor,
        id: u64,
    },
    Task {
        request: Request,
    },
    Children {
        request: Request,
        after: Option<u64>,
    },
    Prepare {
        target: ExecutionController,
    },
    Handoff {
        next: ExecutionLease,
    },
    SealPortable {
        offer: crate::portable_execution::Offer,
    },
    EnrollDevice {
        profile: device::Profile,
    },
    RegisterDeviceTask {
        profile: device::Profile,
        request: Request,
    },
    /// Host opt-in for one exact delegated task; does not dispatch anything.
    AuthorizeWorkerDeviceTask {
        profile: device::Profile,
        request: Request,
        worker: Actor,
    },
    DeviceTask {
        id: u64,
    },
    EnrollWatchdog {
        request: Request,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        recover_background: bool,
    },
    WatchdogAlerts {
        request: Request,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    Status {
        controller: ExecutionController,
        epoch: u64,
        provider_configured: bool,
    },
    Sessions {
        rows: Vec<Session>,
    },
    NewSession {
        core: Actor,
    },
    Submitted {
        request: Request,
    },
    Cancellation {
        cancelled: bool,
    },
    Activated,
    Advanced {
        changed: bool,
        pending: bool,
    },
    WaitingForProvider,
    WorkerPermissionReviews {
        rows: Vec<PermissionApplication>,
    },
    WorkerPermissionReviewed {
        approved: Option<bool>,
    },
    WorkerAutoReviewSet,
    WorkerDeleted {
        deleted: bool,
    },
    GithubConfigured,
    GithubPollStarted,
    GithubPollStatus {
        status: Option<crate::GithubPollStatus>,
    },
    GithubReadGrant {
        changed: bool,
    },
    GithubCommentHead {
        draft: Option<GithubCommentDraft>,
    },
    GithubCommentApproved {
        approved: bool,
    },
    GithubCommentStarted {
        started: bool,
    },
    GithubCommentAdvanced {
        changed: bool,
    },
    GithubCommentStatus {
        delivery: Option<NoticeDelivery>,
        progress: Option<GithubCommentProgress>,
    },
    ConversationNotices {
        rows: Vec<ConversationNotice>,
    },
    /// The first record after the supplied cursor does not fit by itself.
    /// This key identifies the record; it is not an advanced cursor.
    ConversationNoticeTooLarge {
        key: ActionKey,
    },
    CalendarConfigured,
    CalendarStatus {
        status: Option<crate::calendar::Status>,
    },
    TelegramProvisioned {
        webhook: crate::telegram::Webhook,
    },
    PostmarkProvisioned {
        webhook: crate::postmark::Webhook,
    },
    TimerCreated {
        id: u64,
    },
    TimerCancelled {
        cancelled: bool,
    },
    Task {
        phase: Option<Phase>,
        actor: Option<Actor>,
    },
    Children {
        rows: Vec<ChildTask>,
    },
    Prepared {
        lease: ExecutionLease,
    },
    HandedOff,
    PortableSealed,
    DeviceEnrolled {
        credential: device::Credential,
    },
    DeviceTaskRegistered {
        id: u64,
    },
    WorkerDeviceTaskAuthorized {
        authorized: bool,
    },
    DeviceTask {
        status: Option<device::Status>,
    },
    WatchdogEnrolled {
        credential: watchdog::Credential,
    },
    WatchdogAlerts {
        actions: Vec<watchdog::Action>,
    },
}

#[derive(Serialize, Deserialize)]
pub struct GithubCommentDraft {
    pub key: ActionKey,
    pub kind: Notice,
    pub text: String,
}

#[derive(Serialize, Deserialize)]
pub struct ChildTask {
    pub request: Request,
    pub worker: Actor,
    pub phase: Phase,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRequest {
    lease: ExecutionLease,
    command: Command,
}

#[derive(Serialize)]
struct BorrowedRequest<'a> {
    lease: &'a ExecutionLease,
    command: Command,
}

/// HTTPS-only client. A transport failure is an unknown command outcome;
/// mutations are not retried automatically. After an ambiguous handoff, the
/// target can query status with its retained prepared lease.
pub struct Client {
    endpoint: url::Url,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(endpoint: &str) -> Result<Self> {
        Self::with_ca(endpoint, None)
    }

    pub(crate) fn with_ca(endpoint: &str, ca: Option<&Path>) -> Result<Self> {
        let endpoint = url::Url::parse(endpoint)?;
        ensure!(
            endpoint.scheme() == "https"
                && endpoint.host().is_some()
                && endpoint.path() == PATH
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none(),
            "Expected an HTTPS authority URL ending in {PATH}"
        );
        let mut builder = ureq::Agent::config_builder()
            .https_only(true)
            .proxy(None)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(15)));
        if let Some(path) = ca {
            const MAX_CA_BYTES: u64 = 65_536;
            let mut pem = Vec::new();
            std::fs::File::open(path)?
                .take(MAX_CA_BYTES + 1)
                .read_to_end(&mut pem)?;
            ensure!(
                !pem.is_empty() && pem.len() as u64 <= MAX_CA_BYTES,
                "Invalid authority CA file size"
            );
            let ca = ureq::tls::Certificate::from_pem(&pem)
                .context("Invalid authority CA certificate")?;
            builder = builder.tls_config(
                ureq::tls::TlsConfig::builder()
                    .root_certs(ureq::tls::RootCerts::from(vec![ca]))
                    .build(),
            );
        }
        let agent = builder.build().into();
        Ok(Self { endpoint, agent })
    }

    pub fn exchange(&self, lease: &ExecutionLease, command: Command) -> Result<Reply> {
        let body = serde_json::to_vec(&BorrowedRequest { lease, command })?;
        self.post(&self.endpoint, &body)
    }

    pub(crate) fn device_exchange(&self, request: &device::Wire<'_>) -> Result<device::Reply> {
        let endpoint = self.endpoint.join(device::PATH)?;
        self.post(&endpoint, &serde_json::to_vec(request)?)
    }

    pub(crate) fn watchdog_exchange(
        &self,
        request: &watchdog::BorrowedWire<'_>,
    ) -> Result<watchdog::Reply, watchdog::ProbeError> {
        use watchdog::ProbeError;
        let endpoint = self
            .endpoint
            .join(watchdog::PATH)
            .map_err(|_| ProbeError::Failed)?;
        let body = serde_json::to_vec(request).map_err(|_| ProbeError::Failed)?;
        if body.len() > MAX_REQUEST {
            return Err(ProbeError::Failed);
        }
        let mut response = self
            .agent
            .post(endpoint.as_str())
            .header("content-type", "application/json")
            .send(&body)
            .map_err(|err| match err {
                ureq::Error::StatusCode(403) => ProbeError::Denied,
                ureq::Error::StatusCode(502..=504)
                | ureq::Error::Io(_)
                | ureq::Error::HostNotFound => ProbeError::Unavailable,
                ureq::Error::Timeout(_) => ProbeError::TimedOut,
                _ => ProbeError::Failed,
            })?;
        if response.status() != 200 {
            return Err(ProbeError::Failed);
        }
        let mut bytes = Vec::new();
        response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .reader()
            .read_to_end(&mut bytes)
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::TimedOut => ProbeError::TimedOut,
                _ => ProbeError::Failed,
            })?;
        serde_json::from_slice(&bytes).map_err(|_| ProbeError::Failed)
    }

    fn post<T: serde::de::DeserializeOwned>(&self, endpoint: &url::Url, body: &[u8]) -> Result<T> {
        ensure!(body.len() <= MAX_REQUEST, "Authority request too large");
        let mut response = self
            .agent
            .post(endpoint.as_str())
            .header("content-type", "application/json")
            .send(body)
            .map_err(|error| match error {
                ureq::Error::StatusCode(403) => anyhow::anyhow!("Current execution lease required"),
                ureq::Error::StatusCode(409) => anyhow::anyhow!(
                    "Authority command could not finish; reconcile state before retrying"
                ),
                ureq::Error::StatusCode(503) => {
                    anyhow::anyhow!("Authority unavailable; reconcile state before retrying")
                }
                _ => anyhow::anyhow!("Authority exchange failed; reconcile state before retrying"),
            })?;
        ensure!(response.status() == 200, "Unexpected authority response");
        let mut body = Vec::new();
        response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE)
            .reader()
            .read_to_end(&mut body)?;
        Ok(serde_json::from_slice(&body)?)
    }
}

enum Work {
    Control(WireRequest, oneshot::Sender<Answer<Reply>>),
    Device(
        device::Wire<'static>,
        oneshot::Sender<Answer<device::Reply>>,
    ),
    Watchdog(watchdog::Wire, oneshot::Sender<Answer<watchdog::Reply>>),
    TimerPulse(oneshot::Sender<()>),
    GithubWebhook {
        core: Actor,
        connection: u64,
        event: String,
        signature: String,
        body: Bytes,
        reply: oneshot::Sender<StatusCode>,
    },
    Telegram {
        connection: u64,
        token: String,
        body: Bytes,
        reply: oneshot::Sender<crate::telegram::Delivery>,
    },
    Postmark {
        connection: u64,
        password: String,
        body: Bytes,
        reply: oneshot::Sender<crate::postmark::Delivery>,
    },
}
enum Answer<T> {
    Reply(T),
    Denied,
    Failed,
}

/// Serve a previously leased workspace. Bare HTTP only binds to loopback;
/// cross-device deployments put a trusted HTTPS reverse proxy in front of it.
/// Provisioning is local and lease-bound, so restarting the service cannot
/// reapply the old controller's configuration after a handoff.
pub async fn serve(
    dir: PathBuf,
    listen: SocketAddr,
    provision: Option<HostProvision>,
) -> Result<()> {
    ensure!(
        listen.ip().is_loopback(),
        "The authority backend must bind to loopback behind HTTPS"
    );
    let listener = tokio::net::TcpListener::bind(listen).await?;
    let (sender, mut receiver) = mpsc::channel::<Work>(16);
    let (ready, boot) = oneshot::channel();
    std::thread::Builder::new()
        .name("dl-execution-authority".into())
        .spawn(move || {
            let mut backend = match open_service(&dir, provision) {
                Ok(backend) => {
                    let _ = ready.send(Ok(()));
                    backend
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            while let Some(work) = receiver.blocking_recv() {
                match work {
                    Work::Control(request, reply) => {
                        let result = execute(&mut backend, request);
                        if backend.store.leave_remote().is_err() {
                            return;
                        }
                        let _ = reply.send(result);
                    }
                    Work::Device(request, reply) => {
                        let result = backend.store.device_command(request);
                        if backend.store.leave_remote().is_err() {
                            return;
                        }
                        let _ = reply.send(match result {
                            Ok(Some(answer)) => Answer::Reply(answer),
                            Ok(None) => Answer::Denied,
                            Err(_) => Answer::Failed,
                        });
                    }
                    Work::Watchdog(request, reply) => {
                        let attempt = backend
                            .runner
                            .background_attempt(&request.credential.request);
                        let result = backend.store.watchdog_report(
                            &request.credential,
                            request.expected,
                            attempt,
                        );
                        if backend.store.leave_remote().is_err() {
                            return;
                        }
                        let _ = reply.send(match result {
                            Ok(Some(answer)) => Answer::Reply(answer),
                            Ok(None) => Answer::Denied,
                            Err(_) => Answer::Failed,
                        });
                    }
                    Work::TimerPulse(done) => {
                        if let Err(error) = backend.store.pump_timers(true) {
                            eprintln!("Timer ingress failed: {error:#}");
                        }
                        if backend.store.leave_remote().is_err() {
                            return;
                        }
                        if let Err(error) = backend.calendar.pump(&mut backend.store, true) {
                            eprintln!("Calendar ingress failed: {error:#}");
                        }
                        if backend.store.leave_remote().is_err() {
                            return;
                        }
                        let _ = done.send(());
                    }
                    Work::GithubWebhook {
                        core,
                        connection,
                        event,
                        signature,
                        body,
                        reply,
                    } => {
                        let status = match backend
                            .github
                            .verify_webhook(core, connection, &event, &signature, &body)
                        {
                            Err(_) => StatusCode::FORBIDDEN,
                            Ok(events) => match backend.store.apply_github_webhook(core, events) {
                                Ok(true) => StatusCode::NO_CONTENT,
                                Ok(false) | Err(_) => StatusCode::SERVICE_UNAVAILABLE,
                            },
                        };
                        if backend.store.leave_remote().is_err() {
                            return;
                        }
                        let _ = reply.send(status);
                    }
                    Work::Telegram {
                        connection,
                        token,
                        body,
                        reply,
                    } => {
                        let result = backend.store.telegram_delivery(connection, &token, &body);
                        if backend.store.leave_remote().is_err() {
                            return;
                        }
                        let _ =
                            reply.send(result.unwrap_or(crate::telegram::Delivery::Unavailable));
                    }
                    Work::Postmark {
                        connection,
                        password,
                        body,
                        reply,
                    } => {
                        let result = backend
                            .store
                            .postmark_delivery(connection, &password, &body);
                        if backend.store.leave_remote().is_err() {
                            return;
                        }
                        let _ =
                            reply.send(result.unwrap_or(crate::postmark::Delivery::Unavailable));
                    }
                }
            }
        })?;
    boot.await.context("Authority writer did not start")??;
    let timer_writer = sender.clone();
    let timer_task = tokio::spawn(async move {
        let mut clock = tokio::time::interval(crate::timer::POLL);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            clock.tick().await;
            let (done, completed) = oneshot::channel();
            // At most one queued pulse. Missed polling ticks are not missed
            // occurrences: the writer always reads the durable cursor.
            if timer_writer.send(Work::TimerPulse(done)).await.is_err() || completed.await.is_err()
            {
                break;
            }
        }
    });
    let app = Router::new()
        .route(PATH, post(handle))
        .route(device::PATH, post(handle_device))
        .route(watchdog::PATH, post(handle_watchdog))
        .route(
            crate::github::WEBHOOK_PATH,
            post(handle_github).layer(DefaultBodyLimit::max(crate::github::WEBHOOK_LIMIT)),
        )
        .route(
            crate::telegram::PATH,
            post(handle_telegram).layer(DefaultBodyLimit::max(crate::telegram::MAX_BODY)),
        )
        .route(
            crate::postmark::PATH,
            post(handle_postmark).layer(DefaultBodyLimit::max(crate::postmark::MAX_BODY)),
        )
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .with_state(sender);
    let result = axum::serve(listener, app).await;
    timer_task.abort();
    result?;
    Ok(())
}

fn open_service(dir: &Path, provision: Option<HostProvision>) -> Result<Backend> {
    let store = Store::open_authority_service(&dir.join("dl.sqlite"))?;
    let mut backend = Backend::from_store(store)?;
    backend.store.install_remote_guard()?;
    if let Some(HostProvision {
        lease,
        config,
        notices,
    }) = provision
    {
        ensure!(
            backend.store.enter_remote(&lease)?,
            "Provision requires the current execution lease"
        );
        backend.save_config(config)?;
        backend
            .runner
            .notices
            .provision(&mut backend.store, notices)?;
        backend.store.leave_remote()?;
    }
    Ok(backend)
}

fn execute(backend: &mut Backend, request: WireRequest) -> Answer<Reply> {
    match backend.store.enter_remote(&request.lease) {
        Ok(true) => (),
        Ok(false) => return Answer::Denied,
        Err(_) => return Answer::Failed,
    }
    match apply(backend, request) {
        Ok(reply) => Answer::Reply(reply),
        Err(_) => Answer::Failed,
    }
}

#[derive(Default)]
struct JsonByteCount(u64);

impl std::io::Write for JsonByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len() as u64);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn conversation_notice_reply(
    store: &Store,
    core: Actor,
    after: Option<ActionKey>,
    limit: u32,
) -> Result<Reply> {
    let mut empty = JsonByteCount::default();
    serde_json::to_writer(&mut empty, &Reply::ConversationNotices { rows: vec![] })?;
    ensure!(
        empty.0 <= MAX_RESPONSE,
        "Notice reply envelope exceeds the wire limit"
    );
    // Same compact JSON codec as dispatch. Charge one comma per row, with
    // a credit for the first. Stop before the first row that will not fit.
    let mut budget = MAX_RESPONSE - empty.0 + 1;
    let mut rows = Vec::new();
    let mut oversized = None;
    store.visit_conversation_notices(core, after, limit, |row| {
        let mut encoded = JsonByteCount::default();
        serde_json::to_writer(&mut encoded, &row)?;
        let cost = encoded.0.saturating_add(1);
        if cost > budget {
            if rows.is_empty() {
                oversized = Some(row.key);
            }
            return Ok(false);
        }
        budget -= cost;
        rows.push(row);
        Ok(true)
    })?;
    Ok(match oversized {
        Some(key) => Reply::ConversationNoticeTooLarge { key },
        None => Reply::ConversationNotices { rows },
    })
}

fn apply(backend: &mut Backend, request: WireRequest) -> Result<Reply> {
    use Command::*;
    let epoch = request.lease.epoch();
    // Called only inside the request's verified durable lease scope. Keep
    // reads and reviews out of the fallback that can activate the writer.
    let owner_scope = match &request.command {
        WorkerPermissionReviews { core, .. }
        | GithubCommentHead { core }
        | ConversationNotices { core, .. } => Some((*core, *core, false)),
        ReviewWorkerPermission { core, .. }
        | SetWorkerAutoReview { core, .. }
        | DeleteWorker { core, .. } => Some((*core, *core, true)),
        GithubCommentStatus { core, key } => Some((*core, key.core, false)),
        ApproveGithubComment { core, key, .. }
        | StartGithubComment { core, key }
        | AdvanceGithubComment { core, key } => Some((*core, key.core, true)),
        _ => None,
    };
    if let Some((core, target, needs_writer)) = owner_scope {
        ensure!(
            core == target && backend.store.active_session(core),
            "Owner control requires a target in the active Session"
        );
        ensure!(
            !needs_writer || backend.store.foreground,
            "Activate the execution writer before changing Owner controls"
        );
    }
    let reply = match request.command {
        Activate => {
            backend.activate()?;
            Reply::Activated
        }
        WorkerPermissionReviews { core, after, limit } => Reply::WorkerPermissionReviews {
            rows: backend.worker_permission_reviews(core, after, limit.min(REVIEW_PAGE_LIMIT))?,
        },
        ConversationNotices { core, after, limit } => {
            ensure!(notice_cursor_allowed(core, after), "Invalid notice cursor");
            conversation_notice_reply(&backend.store, core, after, limit)?
        }
        ReviewWorkerPermission { core, id, approve } => Reply::WorkerPermissionReviewed {
            approved: backend.review_worker_permission(core, id, approve)?,
        },
        SetWorkerAutoReview {
            core,
            policy_operation,
            enabled,
        } => {
            backend.set_worker_auto_review(core, policy_operation, enabled)?;
            Reply::WorkerAutoReviewSet
        }
        DeleteWorker { core, worker } => Reply::WorkerDeleted {
            deleted: backend.delete_worker(core, worker)?,
        },
        GithubCommentHead { core } => Reply::GithubCommentHead {
            draft: backend
                .agent_router(core)
                .head_action()?
                .and_then(|row| match row.decision {
                    Decision::Tell {
                        kind,
                        channel: Channel::PullComment,
                        text,
                    } if row.key.core == core
                        && row.stage == ActionStage::Pending
                        && row.issued_at.is_none()
                        && kind != Notice::Progress
                        && (1..=4096).contains(&text.len()) =>
                    {
                        Some(GithubCommentDraft {
                            key: row.key,
                            kind,
                            text,
                        })
                    }
                    _ => None,
                }),
        },
        ApproveGithubComment {
            core,
            key,
            target,
            text,
        } => Reply::GithubCommentApproved {
            approved: backend.approve_github_comment(core, key, target, &text)?,
        },
        StartGithubComment { core, key } => Reply::GithubCommentStarted {
            started: backend.start_github_comment(core, key)?,
        },
        AdvanceGithubComment { core, key } => Reply::GithubCommentAdvanced {
            changed: backend
                .github
                .advance_comment(&mut backend.store, core, key)?,
        },
        GithubCommentStatus { core, key } => {
            let delivery = backend.agent_router(core).pull_comment_delivery(key)?;
            let progress = delivery
                .as_ref()
                .and_then(|_| backend.github_comment_progress(core, key));
            Reply::GithubCommentStatus { delivery, progress }
        }
        GithubPollStatus { core, connection } => {
            backend.github.pump_polls(&mut backend.store)?;
            Reply::GithubPollStatus {
                status: backend.github_poll_status(core, connection),
            }
        }
        ConfigureCalendar {
            core,
            connection,
            options,
        } => {
            backend
                .calendar
                .configure(&mut backend.store, core, connection, options)?;
            Reply::CalendarConfigured
        }
        CalendarStatus { core, connection } => Reply::CalendarStatus {
            status: backend.calendar_status(core, connection),
        },
        ProvisionTelegram { core, chat } => Reply::TelegramProvisioned {
            webhook: backend.store.provision_telegram(epoch, core, chat)?,
        },
        ProvisionPostmark { core, recipient } => Reply::PostmarkProvisioned {
            webhook: backend.store.provision_postmark(epoch, core, recipient)?,
        },
        CreateTimer { core, schedule } => Reply::TimerCreated {
            id: backend.store.create_timer(core, schedule)?,
        },
        CancelTimer { core, id } => Reply::TimerCancelled {
            cancelled: backend.store.cancel_timer(core, id)?,
        },
        EnrollDevice { profile } => {
            ensure!(
                backend.store.active_session(profile.core),
                "Device profile requires an active Session"
            );
            Reply::DeviceEnrolled {
                credential: device::enroll(backend.store.device_db(), epoch, profile)?,
            }
        }
        RegisterDeviceTask { profile, request } => {
            ensure!(
                backend.store.kernel.online()
                    && backend.store.active_session(request.core)
                    && backend.task(&request).is_some_and(|job| job.phase.live())
                    && !backend.store.kernel.superseded(&request),
                "Device task requires a live execution request"
            );
            Reply::DeviceTaskRegistered {
                id: device::register(backend.store.device_db(), epoch, &profile, &request)?,
            }
        }
        AuthorizeWorkerDeviceTask {
            profile,
            request,
            worker,
        } => Reply::WorkerDeviceTaskAuthorized {
            authorized: backend
                .store
                .authorize_worker_device(&profile, &request, worker)?,
        },
        DeviceTask { id } => Reply::DeviceTask {
            status: device::status(backend.store.device_db(), id)?,
        },
        EnrollWatchdog {
            request,
            recover_background,
        } => Reply::WatchdogEnrolled {
            credential: backend
                .store
                .enroll_watchdog(epoch, request, recover_background)?,
        },
        WatchdogAlerts { request } => Reply::WatchdogAlerts {
            actions: watchdog::alerts(backend.store.device_db(), epoch, &request)?,
        },
        Status => Reply::Status {
            controller: request.lease.controller(),
            epoch: request.lease.epoch(),
            provider_configured: backend.config().main().is_some(),
        },
        Sessions { after } => Reply::Sessions {
            rows: backend
                .store
                .kernel
                .session_records
                .range((
                    after.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded),
                    std::ops::Bound::Unbounded,
                ))
                .take(32)
                .map(|(_, s)| s.clone())
                .collect(),
        },
        Task { request } => Reply::Task {
            phase: backend.task(&request).map(|j| j.phase.clone()),
            actor: backend.task(&request).map(|j| j.actor),
        },
        Children { request, after } => {
            let mut rows = Vec::new();
            let mut next = after.map_or(Some(0), |key| key.checked_add(1));
            for _ in 0..32 {
                let Some(key) = next else {
                    break;
                };
                let Some((child, job)) =
                    backend.store.kernel.jobs.range(request.child(key)..).next()
                else {
                    break;
                };
                if child.parent().as_ref() != Some(&request) {
                    break;
                }
                next = child.children.last().and_then(|key| key.checked_add(1));
                rows.push(ChildTask {
                    request: child.clone(),
                    worker: job.actor,
                    phase: job.phase.clone(),
                });
            }
            Reply::Children { rows }
        }
        Advance if backend.config().main().is_none() => Reply::WaitingForProvider,
        Prepare { target } => Reply::Prepared {
            lease: backend.store.prepare_remote(target)?,
        },
        SealPortable { offer } => {
            backend.seal_portable_execution(&offer)?;
            Reply::PortableSealed
        }
        Handoff { next } => {
            backend.store.rotate_remote(&next)?;
            backend.stop_handoff_ports();
            backend.runner = Default::default();
            backend.github = Default::default();
            backend.auth.clear();
            backend.pending_titles.clear();
            backend.accepts.clear();
            let mut config = AppConfig::default();
            config.providers.clear();
            config.models.clear();
            backend.save_config(config)?;
            Reply::HandedOff
        }
        command => {
            if let CancelTask { core, request } = &command {
                ensure!(
                    *core == request.core && backend.store.active_session(*core),
                    "Stop target does not belong to the active Session"
                );
            }
            if let Submit { text, .. } = &command {
                ensure!(
                    (1..=MAX_TEXT).contains(&text.len()),
                    "Invalid authority input length"
                );
            }
            if !backend.store.foreground {
                backend.activate()?;
            }
            match command {
                NewSession => Reply::NewSession {
                    core: backend.new_session(SessionBinding::Unbound)?,
                },
                Submit { core, text } => Reply::Submitted {
                    request: Request::root(core, backend.submit(core, text.into())?),
                },
                CancelTask { request, .. } => {
                    backend.cancel(request.clone())?;
                    Reply::Cancellation {
                        cancelled: backend
                            .task(&request)
                            .is_some_and(|job| job.phase == Phase::Cancelled),
                    }
                }
                ConfigureGithub {
                    core,
                    connection,
                    options,
                } => {
                    if let Some(options) = options {
                        backend.configure_github_ingress(core, connection, options)?;
                    } else {
                        backend.disconnect_github_ingress(core, connection);
                    }
                    Reply::GithubConfigured
                }
                PollGithub { core, connection } => {
                    backend.start_github_poll(core, connection)?;
                    Reply::GithubPollStarted
                }
                SetGithubReadGrant {
                    core,
                    worker,
                    scope,
                    enabled,
                } => Reply::GithubReadGrant {
                    changed: backend.set_worker_github_read(core, worker, scope, enabled)?,
                },
                Advance => {
                    let (changed, _) = backend.pump_execution(true)?;
                    Reply::Advanced {
                        changed,
                        pending: backend.needs_pump(),
                    }
                }
                _ => unreachable!("handled without the active writer"),
            }
        }
    };
    Ok(reply)
}

async fn handle(State(sender): State<mpsc::Sender<Work>>, body: Bytes) -> Response {
    dispatch(body, sender, Work::Control).await
}

async fn handle_device(State(sender): State<mpsc::Sender<Work>>, body: Bytes) -> Response {
    dispatch(body, sender, Work::Device).await
}

async fn handle_watchdog(State(sender): State<mpsc::Sender<Work>>, body: Bytes) -> Response {
    dispatch(body, sender, Work::Watchdog).await
}

async fn handle_github(
    State(sender): State<mpsc::Sender<Work>>,
    RoutePath((core, connection)): RoutePath<(Actor, u64)>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    let unique = |name: &'static str, max: usize| {
        let mut values = headers.get_all(name).iter();
        let value = values.next()?.to_str().ok()?;
        ((1..=max).contains(&value.len()) && values.next().is_none()).then(|| value.to_owned())
    };
    let (Some(event), Some(signature)) = (
        unique("x-github-event", 64),
        unique("x-hub-signature-256", 71),
    ) else {
        return StatusCode::FORBIDDEN;
    };
    let (reply, result) = oneshot::channel();
    if sender
        .try_send(Work::GithubWebhook {
            core,
            connection,
            event,
            signature,
            body,
            reply,
        })
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    result.await.unwrap_or(StatusCode::SERVICE_UNAVAILABLE)
}

async fn handle_telegram(
    State(sender): State<mpsc::Sender<Work>>,
    RoutePath(connection): RoutePath<u64>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    use crate::telegram::{self, Delivery};
    let mut tokens = headers.get_all(telegram::SECRET_HEADER).iter();
    let Some(token) = tokens
        .next()
        .and_then(|value| value.to_str().ok())
        .filter(|token| telegram::valid_token(token))
    else {
        return StatusCode::FORBIDDEN;
    };
    if tokens.next().is_some() {
        return StatusCode::FORBIDDEN;
    }
    let (reply, result) = oneshot::channel();
    if sender
        .try_send(Work::Telegram {
            connection,
            token: token.to_owned(),
            body,
            reply,
        })
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    match result.await {
        Ok(Delivery::Accepted) => StatusCode::NO_CONTENT,
        Ok(Delivery::Denied) => StatusCode::FORBIDDEN,
        Ok(Delivery::Malformed) => StatusCode::BAD_REQUEST,
        Ok(Delivery::Unavailable) | Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn handle_postmark(
    State(sender): State<mpsc::Sender<Work>>,
    RoutePath(connection): RoutePath<u64>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    use crate::postmark::{self, Delivery};
    let mut credentials = headers.get_all(header::AUTHORIZATION).iter();
    let Some(password) = credentials
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(postmark::basic_password)
    else {
        return StatusCode::FORBIDDEN;
    };
    if credentials.next().is_some() {
        return StatusCode::FORBIDDEN;
    }
    let (reply, result) = oneshot::channel();
    if sender
        .try_send(Work::Postmark {
            connection,
            password,
            body,
            reply,
        })
        .is_err()
    {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    match result.await {
        Ok(Delivery::Accepted) => StatusCode::OK,
        Ok(Delivery::Denied) => StatusCode::FORBIDDEN,
        Ok(Delivery::Malformed) => StatusCode::BAD_REQUEST,
        Ok(Delivery::Unavailable) | Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn dispatch<T: serde::de::DeserializeOwned, R: Serialize>(
    body: Bytes,
    sender: mpsc::Sender<Work>,
    wrap: impl FnOnce(T, oneshot::Sender<Answer<R>>) -> Work,
) -> Response {
    let parsed = serde_json::from_slice::<crate::agent_tool::StrictValue>(&body)
        .and_then(|v| serde_json::from_value::<T>(v.0));
    let response = if let Ok(request) = parsed {
        let (reply, answer) = oneshot::channel();
        if sender.try_send(wrap(request, reply)).is_err() {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        } else {
            match answer.await {
                Ok(Answer::Reply(reply)) => match serde_json::to_vec(&reply) {
                    Ok(bytes) if bytes.len() as u64 <= MAX_RESPONSE => {
                        ([(header::CONTENT_TYPE, "application/json")], bytes).into_response()
                    }
                    _ => StatusCode::CONFLICT.into_response(),
                },
                Ok(Answer::Denied) => StatusCode::FORBIDDEN.into_response(),
                Ok(Answer::Failed) => StatusCode::CONFLICT.into_response(),
                Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
            }
        }
    } else {
        StatusCode::BAD_REQUEST.into_response()
    };
    ([(header::CACHE_CONTROL, "no-store")], response).into_response()
}

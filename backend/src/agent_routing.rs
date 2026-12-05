//! SQLite translation of DL.AgentRouting's local ingress and durable Router queue.
use crate::{
    Actor, Outcome, Request, SessionStatus, ThreadId, ThreadLink, ThreadPrincipal, kernel::Kernel,
    threads,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::{Duration, Instant};

pub(crate) const LIMIT: u32 = 32;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agent_routers(
    core INTEGER PRIMARY KEY, next_id INTEGER NOT NULL, epoch INTEGER NOT NULL, active INTEGER);
CREATE TABLE IF NOT EXISTS agent_triggers(
    core INTEGER NOT NULL, id INTEGER NOT NULL, source TEXT NOT NULL, source_id TEXT NOT NULL,
    body TEXT NOT NULL, lane INTEGER NOT NULL,
    PRIMARY KEY(core,id), UNIQUE(core,source,source_id)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS agent_assessment_pending ON agent_triggers(core,id) WHERE lane=1;
CREATE TABLE IF NOT EXISTS agent_assessment_rules(
    core INTEGER NOT NULL, scope TEXT NOT NULL, enabled INTEGER NOT NULL, whitelisted INTEGER NOT NULL, decision INTEGER,
    PRIMARY KEY(core,scope)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS agent_assessment_claims(
    nonce INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, event INTEGER NOT NULL,
    generation INTEGER NOT NULL, UNIQUE(core,event));
CREATE TABLE IF NOT EXISTS agent_assessment_receipts(
    core INTEGER NOT NULL, event INTEGER NOT NULL, generation INTEGER NOT NULL, nonce INTEGER NOT NULL,
    verdict TEXT NOT NULL, queued INTEGER NOT NULL, PRIMARY KEY(core,event)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS agent_router_queue(
    seq INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, event INTEGER NOT NULL,
    batch INTEGER, UNIQUE(core,event));
CREATE INDEX IF NOT EXISTS agent_router_queue_seek ON agent_router_queue(core,batch,seq);
CREATE TABLE IF NOT EXISTS agent_batches(
    core INTEGER NOT NULL, epoch INTEGER NOT NULL, events TEXT NOT NULL,
    PRIMARY KEY(core,epoch)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS agent_actions(
    core INTEGER NOT NULL, batch INTEGER NOT NULL, ordinal INTEGER NOT NULL,
    body TEXT NOT NULL, stage INTEGER NOT NULL, issued_at INTEGER, result INTEGER,
    PRIMARY KEY(core,batch,ordinal)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS agent_actions_head ON agent_actions(core,stage,batch,ordinal);
CREATE TABLE IF NOT EXISTS agent_notice_receipts(
    core INTEGER NOT NULL, batch INTEGER NOT NULL, ordinal INTEGER NOT NULL,
    issue_fence INTEGER NOT NULL, remote_id TEXT,
    PRIMARY KEY(core,batch,ordinal)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS agent_local_results(
    core INTEGER NOT NULL, batch INTEGER NOT NULL, ordinal INTEGER NOT NULL, body TEXT NOT NULL,
    PRIMARY KEY(core,batch,ordinal)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS agent_read_context ON agent_local_results(core,batch DESC,ordinal DESC)
    WHERE json_type(body,'$.Read') IS NOT NULL;
CREATE INDEX IF NOT EXISTS agent_delegated_target ON agent_local_results(core,json_extract(body,'$.Delegated'))
    WHERE json_type(body,'$.Delegated') IS NOT NULL;
CREATE TABLE IF NOT EXISTS agent_core_captures(core INTEGER PRIMARY KEY, epoch INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS agent_idle_captures(core INTEGER PRIMARY KEY, epoch INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS agent_core_plans(
    core INTEGER NOT NULL, epoch INTEGER NOT NULL, request_key INTEGER NOT NULL,
    body TEXT NOT NULL, settled INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(core,epoch)) WITHOUT ROWID;
CREATE UNIQUE INDEX IF NOT EXISTS agent_core_plans_pending ON agent_core_plans(core,request_key)
    WHERE settled=0;
CREATE TABLE IF NOT EXISTS agent_idle_tasks(
    core INTEGER NOT NULL, batch INTEGER NOT NULL, ordinal INTEGER NOT NULL,
    event INTEGER NOT NULL, request_key INTEGER NOT NULL,
    PRIMARY KEY(core,batch,ordinal), UNIQUE(core,request_key)) WITHOUT ROWID;";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubKind {
    Pull,
    Comment,
    Review,
    Check,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Human(u64),
    Chat(u64),
    Mail(u64),
    Calendar(u64),
    Github {
        connection: u64,
        instance: u64,
        repository: u64,
        pull: u64,
        kind: GithubKind,
        object: u64,
        revision: String,
    },
    Timer(u64),
    Worker(Actor),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Conversation,
    Im,
    Email,
    PullComment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Notice {
    Progress,
    Ready,
    Decision,
    Blocked,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Trigger {
    pub origin: Source,
    pub source_id: String,
    pub core: Actor,
    pub thread: Option<ThreadId>,
    pub channel: Channel,
    pub content: String,
    pub links: Vec<ThreadLink>,
    pub changes_goal: bool,
}

impl Trigger {
    fn priority(&self) -> bool {
        matches!(self.origin, Source::Human(_))
    }
}

/// Evaluated by the trusted ingress adapter, never by parsing event body fields.
#[derive(Clone, Copy)]
pub struct Admission {
    pub authenticated: bool,
    pub enabled: bool,
    pub whitelisted: bool,
    pub rule: Option<bool>,
}

impl Admission {
    fn accepts(self) -> bool {
        self.authenticated && self.enabled && self.whitelisted
    }
}

/// Scope of current trusted Assessment policy. GitHub object revisions do not
/// create new policy identities.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssessmentScope {
    Human(u64),
    Chat(u64),
    Mail(u64),
    Calendar(u64),
    Github(u64, u64, u64),
    Timer(u64),
    Worker(Actor),
}

impl From<&Source> for AssessmentScope {
    fn from(source: &Source) -> Self {
        match *source {
            Source::Human(id) => Self::Human(id),
            Source::Chat(id) => Self::Chat(id),
            Source::Mail(id) => Self::Mail(id),
            Source::Calendar(id) => Self::Calendar(id),
            Source::Github {
                connection,
                instance,
                repository,
                ..
            } => Self::Github(connection, instance, repository),
            Source::Timer(id) => Self::Timer(id),
            Source::Worker(id) => Self::Worker(id),
        }
    }
}

#[derive(Clone, Copy)]
pub struct AssessmentRule {
    pub enabled: bool,
    pub whitelisted: bool,
    pub decision: Option<bool>,
}

#[derive(Clone, Copy)]
pub(crate) struct AssessmentTicket {
    pub core: Actor,
    event: u64,
    generation: u64,
    nonce: i64,
    pub expires_at: Instant,
}

impl AssessmentTicket {
    pub(crate) fn belongs_to_generation(self, generation: u64) -> bool {
        self.generation == generation
    }
}

pub(crate) const ASSESSMENT_NETWORK_TIMEOUT: Duration = Duration::from_secs(20);
const ASSESSMENT_LIFETIME: Duration = Duration::from_secs(25);

impl Assessment {
    fn label(self) -> &'static str {
        match self {
            Self::Irrelevant => "irrelevant",
            Self::Relevant => "relevant",
            Self::Timeout => "timeout",
            Self::Invalid => "invalid",
        }
    }
}

#[derive(Clone, Copy)]
enum Route {
    Ignore,
    Assess,
    Router,
    Thread(ThreadId),
}

fn gate(input: &Trigger, policy: Admission, subscribed: bool) -> Route {
    if !policy.accepts() {
        Route::Ignore
    } else if input.priority() || input.changes_goal {
        Route::Router
    } else if policy.rule == Some(false) {
        Route::Ignore
    } else if let Some(thread) = input.thread.filter(|_| subscribed) {
        Route::Thread(thread)
    } else if policy.rule == Some(true) {
        Route::Router
    } else {
        Route::Assess
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Assessment {
    Irrelevant,
    Relevant,
    Timeout,
    Invalid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub id: u64,
    pub cause: Trigger,
}

#[derive(Clone, Debug)]
pub enum Dispatch {
    Ignored,
    Assess(Event),
    Queued,
    Deliver(ThreadId, Event),
}

#[derive(Clone, Debug)]
pub struct Batch {
    pub epoch: u64,
    pub events: Vec<Event>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct IdleTicket {
    pub core: Actor,
    pub generation: u64,
    pub epoch: u64,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum IdleAnswer {
    Ignore,
    Dispatch {
        event: u64,
        goal: String,
    },
    Read {
        links: Vec<ThreadLink>,
    },
    Tell {
        notice: IdleNoticeKind,
        channel: IdleNoticeChannel,
        text: String,
    },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IdleNoticeKind {
    Ready,
    Decision,
    Blocked,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IdleNoticeChannel {
    Conversation,
    Im,
    Email,
}

#[derive(Clone, Copy, Default, Serialize)]
pub(crate) struct NoticeRoutesReady {
    pub im: bool,
    pub email: bool,
}

impl IdleAnswer {
    fn actions(&self, routes: NoticeRoutesReady) -> Option<Vec<Decision>> {
        Some(match self {
            Self::Ignore => Vec::new(),
            Self::Dispatch { event, goal }
                if (1..=i64::MAX as u64).contains(event) && (1..=16_384).contains(&goal.len()) =>
            {
                vec![Decision::IdleDispatch {
                    event: *event,
                    goal: goal.clone(),
                }]
            }
            Self::Read { links } if links.len() <= LIMIT as usize => {
                links.iter().cloned().map(Decision::Read).collect()
            }
            Self::Tell {
                notice,
                channel,
                text,
            } if (1..=4096).contains(&text.len()) => {
                let kind = match notice {
                    IdleNoticeKind::Ready => Notice::Ready,
                    IdleNoticeKind::Decision => Notice::Decision,
                    IdleNoticeKind::Blocked => Notice::Blocked,
                };
                let channel = match channel {
                    IdleNoticeChannel::Conversation => Channel::Conversation,
                    IdleNoticeChannel::Im if routes.im => Channel::Im,
                    IdleNoticeChannel::Email if routes.email => Channel::Email,
                    _ => return None,
                };
                vec![Decision::Tell {
                    kind,
                    channel,
                    text: text.clone(),
                }]
            }
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Capture {
    Manual,
    Conversation,
    Idle,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum CorePlan {
    Finish(Outcome),
    FanOut(Vec<String>),
    NativeFanOut(crate::native_router::Decision),
}

impl CorePlan {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Finish(_) => true,
            Self::FanOut(goals) => crate::native_router::valid_goals(goals),
            Self::NativeFanOut(decision) => crate::native_router::valid_goals(&decision.goals),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    IdleDispatch {
        event: u64,
        goal: String,
    },
    Delegate {
        request: Request,
        worker: Actor,
        goal: String,
    },
    Read(ThreadLink),
    Tell {
        kind: Notice,
        channel: Channel,
        text: String,
    },
}

impl Decision {
    fn allowed(
        &self,
        db: &Connection,
        access: threads::Access<'_>,
        reactive: bool,
    ) -> Result<bool> {
        Ok(match self {
            Self::IdleDispatch { event, goal } => {
                (1..=i64::MAX as u64).contains(event) && (1..=16_384).contains(&goal.len())
            }
            Self::Delegate {
                request,
                worker,
                goal,
            } => request.core == access.core && access.belongs(*worker) && !goal.is_empty(),
            Self::Read(link) => access.resolves(db, ThreadPrincipal::Router, link)?,
            Self::Tell { kind, text, .. } => {
                !text.is_empty() && (reactive || *kind != Notice::Progress)
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionKey {
    pub core: Actor,
    pub batch: u64,
    pub index: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStage {
    Pending,
    Issued,
    Unknown,
    Settled,
}

#[derive(Clone, Debug)]
pub struct ActionRow {
    pub key: ActionKey,
    pub decision: Decision,
    pub stage: ActionStage,
    pub issued_at: Option<u64>,
    pub notice_result: Option<bool>,
}

/// Capability handed out only when the issued row commits. Cannot be cloned
/// or reconstructed from a persisted action by the transport.
pub(crate) struct NoticePermit {
    pub key: ActionKey,
    pub issue_fence: u64,
    pub kind: Notice,
    pub channel: Channel,
    pub text: String,
    _committed: (),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoticeDelivery {
    pub key: ActionKey,
    pub stage: ActionStage,
    pub issue_fence: Option<u64>,
    pub remote_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConversationNotice {
    pub key: ActionKey,
    pub kind: Notice,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum LocalResult {
    Delegated(Request),
    DelegationRejected,
    Read(Option<crate::ThreadObject>),
    NativeRead(Option<crate::ThreadObject>),
}

#[derive(Serialize)]
pub(crate) struct ReadReceipt {
    key: ActionKey,
    link: ThreadLink,
    observation: Option<crate::ThreadObject>,
}

pub struct Router<'a> {
    pub(crate) db: &'a mut Connection,
    pub(crate) kernel: &'a Kernel,
    pub(crate) core: Actor,
    pub(crate) foreground: bool,
    pub(crate) generation: u64,
}

impl Router<'_> {
    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn writable(&self) -> Result<()> {
        ensure!(
            self.foreground
                && self
                    .kernel
                    .session_records
                    .get(&self.core)
                    .is_some_and(|row| row.status == SessionStatus::Active),
            "Router session is not active"
        );
        Ok(())
    }

    /// The admission decision and any Thread append share a single transaction.
    pub fn ingest(&mut self, input: Trigger, policy: Admission) -> Result<Dispatch> {
        self.writable()?;
        ensure!(
            !matches!(
                input.origin,
                Source::Human(0)
                    | Source::Github { .. }
                    | Source::Timer(_)
                    | Source::Chat(_)
                    | Source::Mail(_)
                    | Source::Calendar(_)
            ),
            "Reserved trigger source"
        );
        if input.core != self.core || input.source_id.is_empty() || !policy.accepts() {
            return Ok(Dispatch::Ignored);
        }
        let access = threads::Access {
            kernel: self.kernel,
            core: self.core,
        };
        let tx = self.db.transaction()?;
        let dispatch = ingest_in(&tx, access, input, policy)?;
        tx.commit()?;
        Ok(dispatch)
    }

    pub(crate) fn ingest_github(
        &mut self,
        events: Vec<crate::github::Ingress>,
        checkpoint: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<crate::GithubIngressReport> {
        self.writable()?;
        ensure!(
            self.kernel.online(),
            "GitHub ingress is unavailable offline"
        );
        let tx = self.db.transaction()?;
        let report = stage_github(&tx, self.kernel, self.core, events)?;
        checkpoint(&tx)?;
        tx.commit()?;
        Ok(report)
    }
}

pub(crate) fn stage_github(
    tx: &Connection,
    kernel: &Kernel,
    core: Actor,
    events: Vec<crate::github::Ingress>,
) -> Result<crate::GithubIngressReport> {
    let access = threads::Access { kernel, core };
    let mut report = crate::GithubIngressReport {
        received: events.len(),
        inserted: 0,
    };
    for event in events {
        let (mut input, topic) = event.into_parts();
        ensure!(input.core == core, "GitHub event has a different Session");
        let mut policy = assessment_policy(tx, access, &input.origin)?;
        if input.source_id == "github-automation" {
            policy.rule = Some(policy.rule.unwrap_or(true));
        }
        if !policy.accepts()
            || trigger_seen(
                tx,
                core as i64,
                &serde_json::to_string(&input.origin)?,
                &input.source_id,
            )?
        {
            continue;
        }
        let thread = threads::open_topic(tx, core, &topic)?;
        input.thread = Some(thread);
        input.links.push(ThreadLink::Thread(thread));
        ingest_in(tx, access, input, policy)?;
        report.inserted += 1;
    }
    Ok(report)
}

/// Stage a trusted Owner event in the same writer transaction as the fact.
pub(crate) fn stage_owner_ingress(
    tx: &Connection,
    kernel: &Kernel,
    position: u64,
    fact: &crate::Event,
) -> Result<()> {
    crate::timer::stage_session(tx, fact)?;
    let (core, body) = match fact {
        crate::Event::Accept(core, _, body, _) => (*core, body),
        crate::Event::Follow(request, _, body) => (request.core, body),
        _ => return Ok(()),
    };
    ensure!(
        kernel
            .session_records
            .get(&core)
            .is_some_and(|row| row.status == SessionStatus::Active),
        "Router session is not active"
    );
    let input = Trigger {
        origin: Source::Human(0),
        source_id: position.to_string(),
        core,
        thread: None,
        channel: Channel::Conversation,
        content: body.text.clone(),
        links: Vec::new(),
        changes_goal: true,
    };
    let admission = Admission {
        authenticated: true,
        enabled: true,
        whitelisted: true,
        rule: None,
    };
    ensure!(
        matches!(
            ingest_in(tx, threads::Access { kernel, core }, input, admission)?,
            Dispatch::Queued
        ),
        "Could not queue the Owner trigger"
    );
    Ok(())
}

pub(crate) fn stage_timer(
    tx: &Connection,
    kernel: &Kernel,
    core: Actor,
    schedule: u64,
    at: u64,
    content: &str,
) -> Result<()> {
    let access = threads::Access { kernel, core };
    let origin = Source::Timer(schedule);
    let mut policy = assessment_policy(tx, access, &origin)?;
    if !policy.accepts() {
        return Ok(());
    }
    policy.rule = Some(policy.rule.unwrap_or(true));
    ingest_in(
        tx,
        access,
        Trigger {
            origin,
            source_id: at.to_string(),
            core,
            thread: None,
            channel: Channel::Conversation,
            content: content.to_owned(),
            links: Vec::new(),
            changes_goal: false,
        },
        policy,
    )?;
    Ok(())
}

pub(crate) fn stage_group_chat(
    tx: &Connection,
    kernel: &Kernel,
    binding: &crate::telegram::Binding,
    message: i64,
    text: &str,
) -> Result<()> {
    let core = binding.core;
    let access = threads::Access { kernel, core };
    let origin = Source::Chat(binding.id);
    let source_id = message.to_string();
    let policy = assessment_policy(tx, access, &origin)?;
    if !policy.accepts()
        || trigger_seen(
            tx,
            core as i64,
            &serde_json::to_string(&origin)?,
            &source_id,
        )?
    {
        return Ok(());
    }
    let thread = threads::open_topic(tx, core, &binding.topic())?;
    ingest_in(
        tx,
        access,
        Trigger {
            origin,
            source_id,
            core,
            thread: Some(thread),
            channel: Channel::Im,
            content: text.to_owned(),
            links: vec![ThreadLink::Thread(thread)],
            changes_goal: false,
        },
        policy,
    )?;
    Ok(())
}

pub(crate) fn stage_inbound_mail(
    tx: &Connection,
    kernel: &Kernel,
    binding: &crate::postmark::Binding,
    message: &str,
    text: &str,
) -> Result<()> {
    let core = binding.core;
    let access = threads::Access { kernel, core };
    let origin = Source::Mail(binding.connection);
    let policy = assessment_policy(tx, access, &origin)?;
    if !policy.accepts()
        || trigger_seen(tx, core as i64, &serde_json::to_string(&origin)?, message)?
    {
        return Ok(());
    }
    let thread = threads::open_topic(tx, core, &binding.topic())?;
    ingest_in(
        tx,
        access,
        Trigger {
            origin,
            source_id: message.into(),
            core,
            thread: Some(thread),
            channel: Channel::Email,
            content: text.into(),
            links: vec![ThreadLink::Thread(thread)],
            changes_goal: false,
        },
        policy,
    )?;
    Ok(())
}

pub(crate) fn stage_calendar(
    tx: &Connection,
    kernel: &Kernel,
    binding: &crate::calendar::Binding,
    id: i64,
    text: &str,
) -> Result<bool> {
    let core = binding.core;
    let access = threads::Access { kernel, core };
    let origin = Source::Calendar(binding.connection);
    let policy = assessment_policy(tx, access, &origin)?;
    if !policy.accepts() {
        return Ok(false);
    }
    let thread = threads::open_topic(tx, core, &binding.topic())?;
    Ok(!matches!(
        ingest_in(
            tx,
            access,
            Trigger {
                origin,
                source_id: id.to_string(),
                core,
                thread: Some(thread),
                channel: Channel::Conversation,
                content: text.into(),
                links: vec![ThreadLink::Thread(thread)],
                changes_goal: false,
            },
            policy
        )?,
        Dispatch::Ignored
    ))
}

fn ingest_in(
    tx: &Connection,
    access: threads::Access<'_>,
    input: Trigger,
    policy: Admission,
) -> Result<Dispatch> {
    // AgentRouting.ingest refuses these before consuming an identity or
    // advancing the allocator, including for internal connector callers.
    if input.core != access.core || input.source_id.is_empty() || !policy.accepts() {
        return Ok(Dispatch::Ignored);
    }
    let core = access.core as i64;
    let source = serde_json::to_string(&input.origin)?;
    if trigger_seen(tx, core, &source, &input.source_id)? {
        return Ok(Dispatch::Ignored);
    }
    let (id, epoch, _) = meta(tx, core)?;
    ensure!(id <= i64::MAX as u64, "Router event IDs exhausted");
    let subscriber = input
        .thread
        .map(|thread| threads::has_subscriber(tx, access, thread))
        .transpose()?
        .unwrap_or(false);
    let route = gate(&input, policy, subscriber);
    let body = serde_json::to_string(&input)?;
    let lane = if matches!(route, Route::Assess) { 1 } else { 0 };
    tx.execute(
        "INSERT INTO agent_triggers(core,id,source,source_id,body,lane) VALUES (?1,?2,?3,?4,?5,?6)",
        params![core, id, source, input.source_id, body, lane],
    )?;
    // Zero is the SQLite representation of the exhausted next-ID sentinel.
    let next = if id == i64::MAX as u64 { 0 } else { id + 1 };
    let event = Event { id, cause: input };
    let dispatch = match route {
        Route::Ignore => Dispatch::Ignored,
        Route::Assess => Dispatch::Assess(event),
        Route::Router => {
            if event.cause.priority() {
                let epoch = next_epoch(epoch)?;
                tx.execute("DELETE FROM agent_core_captures WHERE core=?1", [core])?;
                tx.execute("DELETE FROM agent_idle_captures WHERE core=?1", [core])?;
                tx.execute(
                    "UPDATE agent_router_queue SET batch=NULL WHERE core=?1 AND batch IS NOT NULL",
                    [core],
                )?;
                tx.execute(
                    "UPDATE agent_routers SET epoch=?2,active=NULL WHERE core=?1",
                    params![core, epoch],
                )?;
            }
            enqueue(tx, core, id)?;
            Dispatch::Queued
        }
        Route::Thread(thread) => {
            threads::append_in(
                tx,
                access,
                thread,
                ThreadPrincipal::Router,
                &format!("trigger/{id}"),
                &event.cause.content,
                &event.cause.links,
            )?;
            Dispatch::Deliver(thread, event)
        }
    };
    tx.execute(
        "UPDATE agent_routers SET next_id=?2 WHERE core=?1",
        params![core, next],
    )?;
    Ok(dispatch)
}

fn trigger_seen(db: &Connection, core: i64, source: &str, id: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_triggers WHERE core=?1 AND source=?2 AND source_id=?3)",
        params![core, source, id],
        |r| r.get(0),
    )?)
}

impl Router<'_> {
    /// Host/source adapter command; never driven by the model. The current
    /// policy is read both before sending and when committing the verdict.
    pub fn set_assessment_rule(
        &mut self,
        scope: &AssessmentScope,
        rule: AssessmentRule,
    ) -> Result<()> {
        self.writable()?;
        self.db.execute("INSERT INTO agent_assessment_rules(core,scope,enabled,whitelisted,decision) VALUES (?1,?2,?3,?4,?5)
            ON CONFLICT(core,scope) DO UPDATE SET enabled=excluded.enabled,whitelisted=excluded.whitelisted,decision=excluded.decision",
            params![self.core as i64,serde_json::to_string(scope)?,rule.enabled,rule.whitelisted,rule.decision])?;
        Ok(())
    }

    pub(crate) fn claim_assessment(
        &mut self,
        id: u64,
    ) -> Result<Option<(AssessmentTicket, Option<Event>)>> {
        self.writable()?;
        let now = Instant::now();
        let core = self.core as i64;
        let access = threads::Access {
            kernel: self.kernel,
            core: self.core,
        };
        let tx = self.db.transaction()?;
        let body = tx
            .query_row(
                "SELECT body FROM agent_triggers t WHERE core=?1 AND id=?2 AND lane=1
                 AND NOT EXISTS(SELECT 1 FROM agent_assessment_claims c WHERE c.core=t.core AND c.event=t.id)",
                params![core, id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        let Some(body) = body else {
            return Ok(None);
        };
        let input: Trigger = serde_json::from_str(&body)?;
        let offer = assessment_allowed(&tx, access, &input)?.then_some(Event { id, cause: input });
        tx.execute(
            "INSERT INTO agent_assessment_claims(core,event,generation) VALUES (?1,?2,?3)",
            params![core, id, self.generation],
        )?;
        let ticket = AssessmentTicket {
            core: self.core,
            event: id,
            generation: self.generation,
            nonce: tx.last_insert_rowid(),
            expires_at: now + ASSESSMENT_LIFETIME,
        };
        tx.commit()?;
        Ok(Some((ticket, offer)))
    }

    pub(crate) fn settle_assessment(
        &mut self,
        ticket: AssessmentTicket,
        received: Assessment,
    ) -> Result<()> {
        if !self.foreground
            || self.core != ticket.core
            || !ticket.belongs_to_generation(self.generation)
        {
            return Ok(());
        }
        let access = threads::Access {
            kernel: self.kernel,
            core: self.core,
        };
        let active = self.kernel.online()
            && self
                .kernel
                .session_records
                .get(&self.core)
                .is_some_and(|row| row.status == SessionStatus::Active);
        let core = self.core as i64;
        let id = ticket.event;
        let tx = self.db.transaction()?;
        let body = tx.query_row("SELECT t.body FROM agent_assessment_claims c JOIN agent_triggers t
            ON t.core=c.core AND t.id=c.event WHERE c.core=?1 AND c.event=?2 AND c.generation=?3 AND c.nonce=?4 AND t.lane=1",
            params![core,id,ticket.generation,ticket.nonce], |r| r.get::<_, String>(0)).optional()?;
        let Some(body) = body else {
            return Ok(());
        };
        let input = serde_json::from_str(&body)?;
        let eligible = active && assessment_allowed(&tx, access, &input)?;
        let verdict = if Instant::now() >= ticket.expires_at {
            Assessment::Timeout
        } else {
            received
        };
        let queued = verdict == Assessment::Relevant && eligible;
        if queued {
            enqueue(&tx, core, id)?;
        }
        tx.execute(
            "UPDATE agent_triggers SET lane=0 WHERE core=?1 AND id=?2",
            params![core, id],
        )?;
        tx.execute("INSERT INTO agent_assessment_receipts(core,event,generation,nonce,verdict,queued) VALUES (?1,?2,?3,?4,?5,?6)",
            params![core,id,ticket.generation,ticket.nonce,verdict.label(),queued])?;
        tx.execute(
            "DELETE FROM agent_assessment_claims WHERE nonce=?1",
            [ticket.nonce],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Capture at most one page of eligible events, in queue order.
    pub fn begin(&mut self) -> Result<Option<Batch>> {
        self.capture(Capture::Manual)
    }

    pub(crate) fn begin_core(&mut self) -> Result<Option<Batch>> {
        self.capture(Capture::Conversation)
    }

    pub(crate) fn begin_idle(&mut self) -> Result<Option<(IdleTicket, Batch)>> {
        Ok(self.capture(Capture::Idle)?.map(|batch| {
            (
                IdleTicket {
                    core: self.core,
                    generation: self.generation,
                    epoch: batch.epoch,
                },
                batch,
            )
        }))
    }

    fn capture(&mut self, mode: Capture) -> Result<Option<Batch>> {
        self.writable()?;
        let core = self.core as i64;
        let tx = self.db.transaction()?;
        let (_, epoch, active) = meta(&tx, core)?;
        if active.is_some() || epoch == i64::MAX as u64 {
            return Ok(None);
        }
        let events = batch_events(&tx, core, None)?;
        if events.is_empty() && mode != Capture::Conversation {
            return Ok(None);
        }
        let epoch = next_epoch(epoch)?;
        tx.execute(
            "UPDATE agent_routers SET epoch=?2,active=?2 WHERE core=?1",
            params![core, epoch],
        )?;
        for ev in &events {
            tx.execute(
                "UPDATE agent_router_queue SET batch=?3 WHERE core=?1 AND event=?2",
                params![core, ev.id, epoch],
            )?;
        }
        match mode {
            Capture::Manual => {}
            Capture::Conversation => {
                tx.execute(
                    "INSERT INTO agent_core_captures(core,epoch) VALUES (?1,?2)",
                    params![core, epoch],
                )?;
            }
            Capture::Idle => {
                tx.execute(
                    "INSERT INTO agent_idle_captures(core,epoch) VALUES (?1,?2)",
                    params![core, epoch],
                )?;
            }
        }
        tx.commit()?;
        Ok(Some(Batch { epoch, events }))
    }

    /// No execution capability is returned from committing a model decision.
    pub fn commit(&mut self, epoch: u64, actions: &[Decision]) -> Result<bool> {
        self.commit_actions(epoch, actions, Capture::Manual)
    }

    pub(crate) fn commit_idle(
        &mut self,
        ticket: IdleTicket,
        answer: &IdleAnswer,
        routes: NoticeRoutesReady,
    ) -> Result<bool> {
        if ticket.core != self.core || ticket.generation != self.generation {
            return Ok(false);
        }
        let Some(actions) = answer.actions(routes) else {
            return Ok(false);
        };
        self.commit_actions(ticket.epoch, &actions, Capture::Idle)
    }

    fn commit_actions(&mut self, epoch: u64, actions: &[Decision], mode: Capture) -> Result<bool> {
        self.writable()?;
        let core = self.core as i64;
        let access = threads::Access {
            kernel: self.kernel,
            core: self.core,
        };
        let tx = self.db.transaction()?;
        let (_, current, active) = meta(&tx, core)?;
        if active != Some(epoch) || current != epoch || actions.len() > LIMIT as usize {
            return Ok(false);
        }
        if core_capture_current(&tx, self.core, epoch)?
            || idle_capture_current(&tx, self.core, epoch)? != (mode == Capture::Idle)
        {
            return Ok(false);
        }
        let events = batch_events(&tx, core, Some(epoch))?;
        if actions
            .iter()
            .any(|action| matches!(action, Decision::IdleDispatch { .. }))
            && !matches!(actions, [Decision::IdleDispatch { event, .. }]
                if mode == Capture::Idle && events.iter().any(|e| e.id == *event && e.cause.core == self.core && e.cause.origin != Source::Human(0)))
        {
            return Ok(false);
        }
        if mode == Capture::Idle
            && matches!(actions, [Decision::Tell { .. }])
            && !events
                .iter()
                .any(|e| e.cause.core == self.core && e.cause.origin != Source::Human(0))
        {
            return Ok(false);
        }
        let reactive = events.iter().any(|event| event.cause.priority());
        for action in actions {
            if !action.allowed(&tx, access, reactive)? {
                return Ok(false);
            }
        }
        for (i, item) in actions.iter().enumerate() {
            tx.execute(
                "INSERT INTO agent_actions(core,batch,ordinal,body,stage) VALUES (?1,?2,?3,?4,0)",
                params![core, epoch, i as u32, serde_json::to_string(item)?],
            )?;
        }
        consume_batch(&tx, self.core, epoch, &events)?;
        if mode == Capture::Idle {
            tx.execute(
                "DELETE FROM agent_idle_captures WHERE core=?1 AND epoch=?2",
                params![core, epoch],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn head_action(&self) -> Result<Option<ActionRow>> {
        head_action(self.db, self.core)
    }

    pub fn local_result(&self, key: ActionKey) -> Result<Option<LocalResult>> {
        if key.core != self.core || key.batch > i64::MAX as u64 {
            return Ok(None);
        }
        self.db
            .query_row(
                "SELECT body FROM agent_local_results WHERE core=?1 AND batch=?2 AND ordinal=?3",
                params![key.core as i64, key.batch, key.index],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|body| decode(&body))
            .transpose()
    }

    pub(crate) fn claim_notice(
        &mut self,
        key: ActionKey,
        generation: u64,
        route: impl FnOnce(Notice, Channel, &str) -> bool,
    ) -> Result<Option<NoticePermit>> {
        self.claim_notice_checked(key, generation, |_, kind, channel, text| {
            Ok(
                matches!(channel, Channel::Conversation | Channel::Im)
                    && route(kind, channel, text),
            )
        })
    }

    pub(crate) fn claim_email(
        &mut self,
        key: ActionKey,
        generation: u64,
        envelope: &crate::notice::email::Envelope,
    ) -> Result<Option<NoticePermit>> {
        self.claim_notice_checked(key, generation, |db, kind, channel, text| {
            Ok(channel == Channel::Email
                && crate::notice::email::allowed(kind, text)
                && crate::notice::email::stage(db, key, envelope)?)
        })
    }

    pub(crate) fn claim_pull_comment(
        &mut self,
        key: ActionKey,
        generation: u64,
        grant: &crate::github::comment::Grant,
    ) -> Result<Option<NoticePermit>> {
        self.claim_notice_checked(key, generation, |db, kind, channel, text| {
            Ok(channel == Channel::PullComment
                && grant.matches(key, kind, text)
                && crate::github::comment::grant(db, key)?.as_ref() == Some(grant))
        })
    }

    fn claim_notice_checked(
        &mut self,
        key: ActionKey,
        generation: u64,
        route: impl FnOnce(&Connection, Notice, Channel, &str) -> Result<bool>,
    ) -> Result<Option<NoticePermit>> {
        self.writable()?;
        if generation != self.generation || key.core != self.core || !self.kernel.online() {
            return Ok(None);
        }
        let tx = self.db.transaction()?;
        let Some(row) = head_action(&tx, self.core)? else {
            return Ok(None);
        };
        let Decision::Tell {
            kind,
            channel,
            text,
        } = row.decision
        else {
            return Ok(None);
        };
        if row.key != key || row.issued_at.is_some() || !route(&tx, kind, channel, &text)? {
            return Ok(None);
        }
        ensure!(tx.execute("UPDATE agent_actions SET stage=1,issued_at=?4 WHERE core=?1 AND batch=?2 AND ordinal=?3 AND stage=0 AND issued_at IS NULL",
            params![key.core as i64,key.batch,key.index,generation])? == 1, "Notice is not pending");
        tx.commit()?;
        Ok(Some(NoticePermit {
            key,
            issue_fence: generation,
            kind,
            channel,
            text,
            _committed: (),
        }))
    }

    pub fn notice_delivery(&self, key: ActionKey) -> Result<Option<NoticeDelivery>> {
        self.notice_delivery_on(key, None)
    }

    pub(crate) fn pull_comment_delivery(&self, key: ActionKey) -> Result<Option<NoticeDelivery>> {
        self.notice_delivery_on(key, Some(Channel::PullComment))
    }

    fn notice_delivery_on(
        &self,
        key: ActionKey,
        required: Option<Channel>,
    ) -> Result<Option<NoticeDelivery>> {
        if key.core != self.core || key.batch > i64::MAX as u64 {
            return Ok(None);
        }
        let Some(row) = action_by_key(self.db, key)? else {
            return Ok(None);
        };
        if row.key != key
            || !matches!(row.decision, Decision::Tell { channel, .. } if required.is_none_or(|c| c == channel))
        {
            return Ok(None);
        }
        let remote_id = self.db.query_row("SELECT remote_id FROM agent_notice_receipts WHERE core=?1 AND batch=?2 AND ordinal=?3",
            params![key.core as i64,key.batch,key.index], |r| r.get::<_,Option<String>>(0)).optional()?.flatten();
        Ok(Some(NoticeDelivery {
            key,
            stage: row.stage,
            issue_fence: row.issued_at,
            remote_id,
        }))
    }
}

fn action_by_key(db: &Connection, key: ActionKey) -> Result<Option<ActionRow>> {
    db.query_row(
        "SELECT batch,ordinal,body,stage,issued_at,result FROM agent_actions
        WHERE core=?1 AND batch=?2 AND ordinal=?3",
        params![key.core as i64, key.batch, key.index],
        action_fields,
    )
    .optional()?
    .map(|fields| decode_action(key.core, fields))
    .transpose()
}

/// For Conversation this row *is* the inbox delivery. It becomes visible at
/// the same commit as the settlement. A remote id is never sourced from a
/// model or a caller-supplied authenticity flag.
pub(crate) fn confirm_notice(
    db: &mut Connection,
    permit: &NoticePermit,
    remote_id: Option<&str>,
) -> Result<bool> {
    confirm_notice_checked(db, permit, remote_id, |_, channel| {
        Ok(matches!(channel, Channel::Conversation | Channel::Im))
    })
}

pub(crate) fn confirm_pull_comment(
    db: &mut Connection,
    permit: &NoticePermit,
    grant: &crate::github::comment::Grant,
    remote_id: &str,
) -> Result<bool> {
    confirm_notice_checked(db, permit, Some(remote_id), |tx, channel| {
        Ok(channel == Channel::PullComment
            && grant.matches(permit.key, permit.kind, &permit.text)
            && crate::github::comment::grant(tx, permit.key)?.as_ref() == Some(grant))
    })
}

pub(crate) fn confirm_email(
    db: &mut Connection,
    permit: &NoticePermit,
    envelope: &crate::notice::email::Envelope,
) -> Result<bool> {
    confirm_notice_checked(db, permit, Some(&envelope.message_id), |tx, channel| {
        Ok(channel == Channel::Email && crate::notice::email::confirms(tx, permit.key, envelope)?)
    })
}

fn confirm_notice_checked(
    db: &mut Connection,
    permit: &NoticePermit,
    remote_id: Option<&str>,
    agrees: impl FnOnce(&Connection, Channel) -> Result<bool>,
) -> Result<bool> {
    let tx = db.transaction()?;
    let key = permit.key;
    let Some(row) = action_by_key(&tx, key)? else {
        return Ok(false);
    };
    if !matches!(row.stage, ActionStage::Issued | ActionStage::Unknown)
        || row.issued_at != Some(permit.issue_fence)
        || !matches!(&row.decision, Decision::Tell { channel,kind,text }
            if *channel == permit.channel && *kind == permit.kind && text == &permit.text)
        || (permit.channel == Channel::Conversation) != remote_id.is_none()
        || !agrees(&tx, permit.channel)?
    {
        return Ok(false);
    }
    tx.execute("INSERT INTO agent_notice_receipts(core,batch,ordinal,issue_fence,remote_id) VALUES (?1,?2,?3,?4,?5)",
        params![key.core as i64,key.batch,key.index,permit.issue_fence,remote_id])?;
    tx.execute(
        "UPDATE agent_actions SET stage=3,result=1 WHERE core=?1 AND batch=?2 AND ordinal=?3",
        params![key.core as i64, key.batch, key.index],
    )?;
    tx.commit()?;
    Ok(true)
}

pub(crate) fn mark_notice_unknown(db: &Connection, key: ActionKey, issue_fence: u64) -> Result<()> {
    db.execute("UPDATE agent_actions SET stage=2 WHERE core=?1 AND batch=?2 AND ordinal=?3 AND stage=1 AND issued_at=?4",
        params![key.core as i64,key.batch,key.index,issue_fence])?;
    Ok(())
}

pub(crate) fn visit_conversation_notices(
    db: &Connection,
    core: Actor,
    after: Option<ActionKey>,
    limit: u32,
    mut visit: impl FnMut(ConversationNotice) -> Result<bool>,
) -> Result<()> {
    if !notice_cursor_allowed(core, after) {
        return Ok(());
    }
    let (batch, ordinal) = after.map_or((0, 0), |key| (key.batch, key.index));
    let mut stmt = db.prepare_cached(
        "SELECT n.batch,n.ordinal,a.body FROM agent_notice_receipts n CROSS JOIN agent_actions a
        ON a.core=n.core AND a.batch=n.batch AND a.ordinal=n.ordinal
        WHERE n.core=?1 AND (n.batch,n.ordinal)>(?2,?3) AND n.remote_id IS NULL AND a.stage=3
        ORDER BY n.batch,n.ordinal LIMIT ?4",
    )?;
    let mut rows = stmt.query(params![core as i64, batch, ordinal, limit.min(LIMIT)])?;
    while let Some(row) = rows.next()? {
        let Decision::Tell {
            channel: Channel::Conversation,
            kind,
            text,
        } = decode(row.get_ref(2)?.as_str()?)?
        else {
            anyhow::bail!("Invalid conversation notice");
        };
        if !visit(ConversationNotice {
            key: ActionKey {
                core,
                batch: row.get(0)?,
                index: row.get(1)?,
            },
            kind,
            text,
        })? {
            break;
        }
    }
    Ok(())
}

pub(crate) fn notice_cursor_allowed(core: Actor, after: Option<ActionKey>) -> bool {
    after.is_none_or(|key| key.core == core && key.batch <= i64::MAX as u64)
}

fn assessment_allowed(
    db: &Connection,
    access: threads::Access<'_>,
    input: &Trigger,
) -> Result<bool> {
    ensure!(
        input.core == access.core,
        "Invalid stored Assessment session"
    );
    let policy = assessment_policy(db, access, &input.origin)?;
    let subscribed = input
        .thread
        .map(|id| threads::has_subscriber(db, access, id))
        .transpose()?
        .unwrap_or(false);
    Ok(matches!(gate(input, policy, subscribed), Route::Assess))
}

fn assessment_policy(
    db: &Connection,
    access: threads::Access<'_>,
    source: &Source,
) -> Result<Admission> {
    let (enabled, whitelisted, rule) = db.query_row(
        "SELECT enabled,whitelisted,decision FROM agent_assessment_rules WHERE core=?1 AND scope=?2",
        params![access.core as i64, serde_json::to_string(&AssessmentScope::from(source))?],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?.unwrap_or((true,true,None));
    Ok(Admission {
        authenticated: true,
        enabled,
        whitelisted,
        rule,
    })
}

pub(crate) fn next_assessment(
    db: &Connection,
    after: Option<Actor>,
    mut enabled: impl FnMut(Actor) -> bool,
) -> Result<Option<(Actor, u64)>> {
    let lower = match after {
        None => i64::MIN,
        Some(core) => match (core as i64).checked_add(1) {
            Some(next) => next,
            None => return Ok(None),
        },
    };
    let mut q = db.prepare_cached("SELECT r.core,(SELECT t.id FROM agent_triggers t
        WHERE t.core=r.core AND t.lane=1 AND NOT EXISTS(SELECT 1 FROM agent_assessment_claims c WHERE c.core=t.core AND c.event=t.id)
        ORDER BY t.id LIMIT 1) FROM agent_routers r WHERE r.core>=?1 ORDER BY r.core")?;
    for row in q.query_map([lower], |r| {
        Ok((r.get::<_, i64>(0)? as Actor, r.get::<_, Option<u64>>(1)?))
    })? {
        let (core, id) = row?;
        if let Some(id) = id
            && enabled(core)
        {
            return Ok(Some((core, id)));
        }
    }
    Ok(None)
}

fn core_capture_current(db: &Connection, core: Actor, epoch: u64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_routers r JOIN agent_core_captures c USING(core)
        WHERE r.core=?1 AND r.epoch=?2 AND r.active=?2 AND c.epoch=?2)",
        params![core as i64, epoch],
        |r| r.get(0),
    )?)
}

fn idle_capture_current(db: &Connection, core: Actor, epoch: u64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_routers r JOIN agent_idle_captures c USING(core)
        WHERE r.core=?1 AND r.epoch=?2 AND r.active=?2 AND c.epoch=?2)",
        params![core as i64, epoch],
        |r| r.get(0),
    )?)
}

/// Seek over router metadata, not Trigger bodies or the history. The per-Core
/// queue probe uses the existing (core,batch,seq) index.
pub(crate) fn next_idle_candidate(
    db: &Connection,
    after: Option<Actor>,
    mut eligible: impl FnMut(Actor) -> bool,
) -> Result<Option<Actor>> {
    let mut q = db.prepare_cached(
        "SELECT core FROM agent_routers r
        WHERE (?1 IS NULL OR r.core>?1) AND r.active IS NULL AND r.epoch<9223372036854775807
        AND EXISTS(SELECT 1 FROM agent_router_queue q WHERE q.core=r.core AND q.batch IS NULL)
        ORDER BY r.core",
    )?;
    for row in q.query_map([after.map(|id| id as i64)], |r| r.get::<_, i64>(0))? {
        let core = row? as Actor;
        if eligible(core) {
            return Ok(Some(core));
        }
    }
    Ok(None)
}

pub(crate) fn abandon_idle_capture(db: &mut Connection, t: IdleTicket) -> Result<bool> {
    let tx = db.transaction()?;
    if !idle_capture_current(&tx, t.core, t.epoch)? {
        return Ok(false);
    }
    let core = t.core as i64;
    tx.execute(
        "UPDATE agent_router_queue SET batch=NULL WHERE core=?1 AND batch=?2",
        params![core, t.epoch],
    )?;
    tx.execute("UPDATE agent_routers SET active=NULL WHERE core=?1", [core])?;
    tx.execute(
        "DELETE FROM agent_idle_captures WHERE core=?1 AND epoch=?2",
        params![core, t.epoch],
    )?;
    tx.commit()?;
    Ok(true)
}

fn consume_batch(db: &Connection, core: Actor, epoch: u64, events: &[Event]) -> Result<()> {
    let core = core as i64;
    let ids: Vec<_> = events.iter().map(|event| event.id).collect();
    db.execute(
        "INSERT INTO agent_batches(core,epoch,events) VALUES (?1,?2,?3)",
        params![core, epoch, serde_json::to_string(&ids)?],
    )?;
    db.execute(
        "DELETE FROM agent_router_queue WHERE core=?1 AND batch=?2",
        params![core, epoch],
    )?;
    db.execute("UPDATE agent_routers SET active=NULL WHERE core=?1", [core])?;
    Ok(())
}

pub(crate) fn install_core_plan(
    db: &mut Connection,
    request: &Request,
    epoch: u64,
    plan: &CorePlan,
) -> Result<bool> {
    let tx = db.transaction()?;
    if !plan.valid()
        || !core_capture_current(&tx, request.core, epoch)?
        || pending_core_plan(&tx, request)?.is_some()
    {
        return Ok(false);
    }
    let core = request.core as i64;
    let events = batch_events(&tx, core, Some(epoch))?;
    consume_batch(&tx, request.core, epoch, &events)?;
    tx.execute(
        "DELETE FROM agent_core_captures WHERE core=?1 AND epoch=?2",
        params![core, epoch],
    )?;
    tx.execute(
        "INSERT INTO agent_core_plans(core,epoch,request_key,body) VALUES (?1,?2,?3,?4)",
        params![core, epoch, request.key, serde_json::to_string(plan)?],
    )?;
    tx.commit()?;
    Ok(true)
}

pub(crate) fn install_core_read(
    db: &mut Connection,
    r: &Request,
    epoch: u64,
    selection: &crate::native_router_read::Selection,
) -> Result<bool> {
    let tx = db.transaction()?;
    if !crate::native_router_read::valid(&selection.link)
        || !core_capture_current(&tx, r.core, epoch)?
        || !crate::native_router_read::available(&tx, r, Some(&selection.correlation))?
    {
        return Ok(false);
    }
    let events = batch_events(&tx, r.core as i64, Some(epoch))?;
    consume_batch(&tx, r.core, epoch, &events)?;
    tx.execute(
        "DELETE FROM agent_core_captures WHERE core=?1 AND epoch=?2",
        params![r.core as i64, epoch],
    )?;
    crate::native_router_read::enqueue(&tx, r, epoch, selection)?;
    tx.commit()?;
    Ok(true)
}

pub(crate) fn abandon_core_capture(db: &mut Connection, core: Actor, epoch: u64) -> Result<()> {
    let tx = db.transaction()?;
    abandon_core_in(&tx, core, epoch)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn abandon_core_in(db: &Connection, core: Actor, epoch: u64) -> Result<()> {
    if !core_capture_current(db, core, epoch)? {
        return Ok(());
    }
    let core = core as i64;
    db.execute(
        "UPDATE agent_router_queue SET batch=NULL WHERE core=?1 AND batch=?2",
        params![core, epoch],
    )?;
    db.execute("UPDATE agent_routers SET active=NULL WHERE core=?1", [core])?;
    db.execute(
        "DELETE FROM agent_core_captures WHERE core=?1 AND epoch=?2",
        params![core, epoch],
    )?;
    Ok(())
}

pub(crate) fn pending_core_plan(db: &Connection, r: &Request) -> Result<Option<(u64, CorePlan)>> {
    db.query_row(
        "SELECT epoch,body FROM agent_core_plans WHERE core=?1 AND request_key=?2 AND settled=0",
        params![r.core as i64, r.key],
        |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
    )
    .optional()?
    .map(|(epoch, body)| Ok((epoch, decode(&body)?)))
    .transpose()
}

pub(crate) fn settle_core_plan(db: &Connection, r: &Request, epoch: u64) -> Result<()> {
    ensure!(db.execute("UPDATE agent_core_plans SET settled=1 WHERE core=?1 AND epoch=?2 AND request_key=?3 AND settled=0",
        params![r.core as i64,epoch,r.key])? == 1, "Router plan is not pending");
    Ok(())
}

fn meta(db: &Connection, core: i64) -> Result<(u64, u64, Option<u64>)> {
    db.execute("INSERT INTO agent_routers(core,next_id,epoch) VALUES (?1,1,0) ON CONFLICT(core) DO NOTHING", [core])?;
    Ok(db.query_row(
        "SELECT next_id,epoch,active FROM agent_routers WHERE core=?1",
        [core],
        |r| {
            let id: u64 = r.get(0)?;
            Ok((
                if id == 0 { i64::MAX as u64 + 1 } else { id },
                r.get(1)?,
                r.get(2)?,
            ))
        },
    )?)
}

fn next_epoch(epoch: u64) -> Result<u64> {
    epoch
        .checked_add(1)
        .filter(|i| *i <= i64::MAX as u64)
        .context("Router epochs exhausted")
}

fn enqueue(db: &Connection, core: i64, id: u64) -> Result<()> {
    db.execute(
        "INSERT INTO agent_router_queue(core,event) VALUES (?1,?2)",
        params![core, id],
    )?;
    Ok(())
}

fn batch_events(db: &Connection, core: i64, epoch: Option<u64>) -> Result<Vec<Event>> {
    let mut q = db.prepare_cached(
        "SELECT q.event,e.body FROM agent_router_queue q
        CROSS JOIN agent_triggers e ON e.core=q.core AND e.id=q.event
        WHERE q.core=?1 AND q.batch IS ?2 ORDER BY q.seq LIMIT ?3",
    )?;
    let rows = q.query_map(params![core, epoch, LIMIT], |r| {
        Ok((r.get(0)?, r.get::<_, String>(1)?))
    })?;
    rows.map(|row| {
        let (id, data) = row?;
        Ok(Event {
            id,
            cause: serde_json::from_str(&data)?,
        })
    })
    .collect()
}

type ActionFields = (u64, u32, String, u8, Option<u64>, Option<bool>);
fn action_fields(r: &rusqlite::Row<'_>) -> rusqlite::Result<ActionFields> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

fn decode_action(
    core: Actor,
    (batch, index, body, stage, issued_at, notice_result): ActionFields,
) -> Result<ActionRow> {
    let stage = match stage {
        0 => ActionStage::Pending,
        1 => ActionStage::Issued,
        2 => ActionStage::Unknown,
        3 => ActionStage::Settled,
        _ => anyhow::bail!("Invalid stored Router action stage"),
    };
    Ok(ActionRow {
        key: ActionKey { core, batch, index },
        decision: decode(&body)?,
        stage,
        issued_at,
        notice_result,
    })
}

fn decode<T: DeserializeOwned>(body: &str) -> Result<T> {
    Ok(serde_json::from_str(body)?)
}

pub(crate) fn head_action(db: &Connection, core: Actor) -> Result<Option<ActionRow>> {
    db.query_row(
        "SELECT batch,ordinal,body,stage,issued_at,result FROM agent_actions
        WHERE core=?1 AND stage=0 ORDER BY batch,ordinal LIMIT 1",
        [core as i64],
        action_fields,
    )
    .optional()?
    .map(|fields| decode_action(core, fields))
    .transpose()
}

/// Seek eligible local actions without skipping an earlier pending action in the
/// same Core. The writer explicitly rechecks the selected head at application.
pub(crate) fn next_local_head(
    db: &Connection,
    after: Option<Actor>,
    notices: bool,
    mut eligible: impl FnMut(Actor, &Decision) -> bool,
) -> Result<Option<ActionKey>> {
    let lower = match after {
        None => i64::MIN,
        Some(core) => match (core as i64).checked_add(1) {
            Some(next) => next,
            None => return Ok(None),
        },
    };
    let mut stmt = db.prepare_cached(
        "SELECT a.core,a.batch,a.ordinal,a.body FROM agent_routers r
         CROSS JOIN agent_actions a ON a.core=r.core
            AND (a.batch,a.ordinal)=(SELECT h.batch,h.ordinal FROM agent_actions h
                WHERE h.core=r.core AND h.stage=0 ORDER BY h.batch,h.ordinal LIMIT 1)
         WHERE r.core>=?1 AND (CASE WHEN ?2 THEN json_type(a.body,'$.tell')='object'
             ELSE (json_type(a.body,'$.read')='object' OR json_type(a.body,'$.delegate')='object'
                OR json_type(a.body,'$.idle_dispatch')='object') END)
         ORDER BY r.core",
    )?;
    let rows = stmt.query_map(params![lower, notices], |row| {
        Ok((
            ActionKey {
                core: row.get::<_, i64>(0)? as Actor,
                batch: row.get(1)?,
                index: row.get(2)?,
            },
            row.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (key, body) = row?;
        if eligible(key.core, &decode(&body)?) {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// Newest snapshots only. Never resolve the link again to build a prompt.
pub(crate) fn read_context(db: &Connection, core: Actor) -> Result<Vec<ReadReceipt>> {
    const CONTEXT_LIMIT: u8 = 8;
    let mut stmt = db.prepare_cached(
        "SELECT r.batch,r.ordinal,a.body,r.body
         FROM agent_local_results r INDEXED BY agent_read_context CROSS JOIN agent_actions a
         ON a.core=r.core AND a.batch=r.batch AND a.ordinal=r.ordinal
         WHERE r.core=?1 AND a.stage=3 AND json_type(r.body,'$.Read') IS NOT NULL
         ORDER BY r.batch DESC,r.ordinal DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![core as i64, CONTEXT_LIMIT], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    rows.map(|row| {
        let (batch, index, action, result) = row?;
        let (Decision::Read(link), LocalResult::Read(observation)) =
            (decode(&action)?, decode(&result)?)
        else {
            anyhow::bail!("Invalid stored Router read receipt");
        };
        Ok(ReadReceipt {
            key: ActionKey { core, batch, index },
            link,
            observation,
        })
    })
    .collect()
}

pub(crate) fn idle_source(db: &Connection, core: Actor, event: u64) -> Result<Option<Event>> {
    db.query_row(
        "SELECT body FROM agent_triggers WHERE core=?1 AND id=?2",
        params![core as i64, event],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|raw| -> Result<_> {
        Ok(Event {
            id: event,
            cause: decode(&raw)?,
        })
    })
    .transpose()
}

pub(crate) fn committed_idle_source(db: &Connection, key: ActionKey, event: u64) -> Result<bool> {
    let ids: String = db.query_row(
        "SELECT events FROM agent_batches WHERE core=?1 AND epoch=?2",
        params![key.core as i64, key.batch],
        |row| row.get(0),
    )?;
    Ok(decode::<Vec<u64>>(&ids)?.contains(&event)
        && idle_source(db, key.core, event)?
            .is_some_and(|row| row.cause.core == key.core && row.cause.origin != Source::Human(0)))
}

pub(crate) fn idle_task_source(db: &Connection, request: &Request) -> Result<Option<Event>> {
    let event = db
        .query_row(
            "SELECT event FROM agent_idle_tasks WHERE core=?1 AND request_key=?2",
            params![request.core as i64, request.key],
            |row| row.get::<_, u64>(0),
        )
        .optional()?;
    event
        .map(|id| idle_source(db, request.core, id)?.context("Missing durable background event"))
        .transpose()
}

pub(crate) fn register_idle_task(
    db: &Connection,
    key: ActionKey,
    event: u64,
    child: &Request,
) -> Result<()> {
    db.execute("INSERT INTO agent_idle_tasks(core,batch,ordinal,event,request_key) VALUES (?1,?2,?3,?4,?5)",
        params![key.core as i64,key.batch,key.index,event,child.key])?;
    local_settle(db, key, &LocalResult::Delegated(child.clone()))
}

pub(crate) fn local_settle(db: &Connection, key: ActionKey, result: &LocalResult) -> Result<()> {
    db.execute(
        "INSERT INTO agent_local_results(core,batch,ordinal,body) VALUES (?1,?2,?3,?4)",
        params![
            key.core as i64,
            key.batch,
            key.index,
            serde_json::to_string(result)?
        ],
    )?;
    ensure!(db.execute(
        "UPDATE agent_actions SET stage=3 WHERE core=?1 AND batch=?2 AND ordinal=?3 AND stage=0",
        params![key.core as i64, key.batch, key.index],
    )? == 1, "Router action is not pending");
    Ok(())
}

pub(crate) fn local_dispatch_provenance(
    db: &Connection,
    child: &Request,
    actor: Actor,
    original: &str,
) -> Result<bool> {
    let mut query = db.prepare_cached(
        "SELECT l.batch,l.ordinal,a.body,a.stage FROM agent_local_results l
         LEFT JOIN agent_actions a USING (core,batch,ordinal)
         WHERE l.core=?1 AND json_type(l.body,'$.Delegated') IS NOT NULL
         AND json_extract(l.body,'$.Delegated')=?2",
    )?;
    let mut rows = query.query(params![child.core as i64, serde_json::to_string(child)?])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    let batch: u64 = row.get(0)?;
    let ordinal: u32 = row.get(1)?;
    let action: Decision = decode(&row.get::<_, String>(2)?)?;
    let settled = row.get::<_, u8>(3)? == 3;
    ensure!(
        settled && rows.next()?.is_none(),
        "Unverified local delegation"
    );
    let matches = match action {
        Decision::Delegate { request, worker, goal } => request == *child && worker == actor && goal == original,
        Decision::IdleDispatch { event, goal } => child.children == [0] && goal == original && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_idle_tasks WHERE (core,batch,ordinal,event,request_key)=(?1,?2,?3,?4,?5))",
            params![child.core as i64,batch,ordinal,event,child.key], |r| r.get(0))?,
        _ => false,
    };
    ensure!(matches, "Local dispatch does not match the stored goal");
    Ok(true)
}

/// Called inside the same transaction as the local backend Restart fact.
pub(crate) fn recover(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM agent_assessment_claims", [])?;
    db.execute("DELETE FROM agent_idle_captures", [])?;
    db.execute("DELETE FROM agent_core_captures", [])?;
    let exhausted: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_routers WHERE epoch=9223372036854775807)",
        [],
        |r| r.get(0),
    )?;
    ensure!(!exhausted, "Router epochs exhausted");
    db.execute(
        "UPDATE agent_router_queue SET batch=NULL WHERE batch IS NOT NULL",
        [],
    )?;
    db.execute("UPDATE agent_routers SET epoch=epoch+1,active=NULL", [])?;
    db.execute("UPDATE agent_actions SET stage=2 WHERE stage=1", [])?;
    Ok(())
}

//! SingleApp.Step + Paging: one local writer, fact and reference share a transaction.
use crate::agent_routing::{self, Assessment, AssessmentTicket, Batch, CorePlan, IdleTicket};
use crate::command_review::{
    self, AutoReviewTicket, CommandReviewDecision, CommandReviewVerdict, GateOutcome,
    PendingCommandReview, TaskReviewState, TerminalMode,
};
use crate::config::AppConfig;
#[cfg(not(target_family = "wasm"))]
use crate::config::config_dir;
use crate::fork::{self, ForkPoint, InheritedTurn, TurnKey};
use crate::frontend_settings::{self, FrontendSettings, FrontendSettingsUpdate};
use crate::kernel::*;
use crate::provider_auth::{OAuthBinding, ProviderKind, StoredCredential};
use crate::user_profile::{self, UserProfile, UserProfileUpdate};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

/// Copy supplied by the local host for a new workspace (DL.Runtime.Welcome.Text).
#[derive(Clone)]
pub struct WelcomeText {
    pub title: String,
    pub question: String,
    pub answer: String,
}

impl Default for WelcomeText {
    fn default() -> Self {
        Self {
            title: "Example session".into(),
            question: "How do I turn a discussion into a next step?".into(),
            answer: "Write down what you agreed on, then pick one thing you can do now.\n\nFor example, after planning a trip, your next step could be: tonight, look up two trains that leave on Saturday and send the times and fares to your travel companions.".into(),
        }
    }
}

/// DL.Runtime.Welcome.history, in chronological order for the fact store.
fn welcome_facts(text: WelcomeText) -> Result<[Event; 7]> {
    ensure!(!text.title.is_empty(), "The example session title is empty");
    let core = 1;
    let request = Request::root(core, 0);
    let turn = Turn {
        actor: core,
        slot: 0,
        epoch: 3,
    };
    let answer = Body::from(text.answer);
    Ok([
        Event::NewSession(core, SessionBinding::Unbound),
        Event::RenameSession(core, text.title),
        Event::Accept(core, 0, Body::from(text.question), request.clone()),
        Event::Tick(core),
        Event::Reply(request.clone(), answer.clone(), turn),
        Event::Publish(
            request,
            Destination::Owner(core),
            Notice::Result(Outcome::Success(answer)),
            turn,
        ),
        Event::EndTurn(turn),
    ])
}

pub struct Store {
    db: Connection,
    config_dir: Option<PathBuf>,
    private_dir: Option<PathBuf>,
    pub terminal: Option<crate::terminal::Host>,
    pub(crate) browser_available: bool,
    pub(crate) terminal_mode_changed: bool,
    pub config: AppConfig,
    pub(crate) session_reasoning: BTreeMap<Actor, Option<crate::ReasoningBudget>>,
    memory_oauth: BTreeMap<String, OAuthBinding>,
    pub frontend_settings: FrontendSettings,
    pub user_profile: UserProfile,
    pub kernel: Kernel,
    pub generation: u64,
    pub foreground: bool,
    volatile: Vec<Event>,
}

/// Ephemeral result of a committed terminal issue. Replay never constructs it.
pub(crate) struct IssuedTerminal {
    call: Call,
    owner: crate::terminal::Owner,
}

impl IssuedTerminal {
    pub(crate) fn into_parts(self) -> (Call, crate::terminal::Owner) {
        (self.call, self.owner)
    }
}

pub struct Boundary<'a> {
    db: &'a Connection,
    k: &'a Kernel,
    terminal: Option<&'a crate::terminal::Host>,
    browser_available: bool,
}

enum Delegation {
    Wait,
    Reject,
    Apply(Event),
}
pub(crate) const ROUTER_MAILBOX_WAIT: &str = "router-mailbox";
const CONVERSATION_FACT: &str = "json_type(body,'$.Accept') IS NOT NULL OR
    json_type(body,'$.Follow') IS NOT NULL OR json_type(body,'$.Reply') IS NOT NULL";
const CONVERSATION_CORE: &str = "coalesce(json_extract(body,'$.Accept[0]'),
    json_extract(body,'$.Follow[0].core'), json_extract(body,'$.Reply[0].core'))";

impl Resources for Boundary<'_> {
    fn available(&self, c: &Call) -> bool {
        c.resource == 0
            || (c.resource == crate::terminal::RESOURCE
                && self.terminal.is_some_and(|host| host.ready()))
            || (c.resource == crate::native_browser::RESOURCE && self.browser_available)
    }
    fn authorized(&self, rev: u64, c: &Call) -> bool {
        self.allows_call(rev, c).unwrap_or(false)
    }
    fn receipt(&self, c: &Call, o: &Outcome) -> bool {
        self.read_receipt(c).ok().flatten().as_ref() == Some(o)
    }
    fn satisfied(&self, r: &Request, source: Turn, why: &str) -> bool {
        match why {
            ROUTER_MAILBOX_WAIT => {
                r.children.is_empty() && agent_routing::has_pending(self.db, r).unwrap_or(false)
            }
            "child" => {
                // Interactive roots from older snapshots used the join tag.
                if r.children.is_empty()
                    && agent_routing::idle_task_source(self.db, r).is_ok_and(|s| s.is_none())
                    && agent_routing::has_pending(self.db, r).unwrap_or(false)
                {
                    return true;
                }
                let mut children = self
                    .k
                    .jobs
                    .iter()
                    .filter(|(id, _)| id.parent().as_ref() == Some(r))
                    .peekable();
                children.peek().is_some() && children.all(|(_, j)| !j.phase.live())
            }
            "device" => self.k.confirmed.keys().any(|c| &c.request == r),
            "permission-review" => true,
            crate::command_review::WAIT_REASON => {
                !crate::team::live(self.k, r, source.actor)
                    || !matches!(
                        command_review::task_review_state(self.db, r, source.actor),
                        Ok(TaskReviewState::Waiting)
                    )
            }
            crate::team::WAIT_REASON => {
                crate::team::waiting(self.k, r, source)
                    && crate::team::ready(self.db, r, source).unwrap_or(false)
            }
            _ => false,
        }
    }
}
impl Boundary<'_> {
    pub(crate) fn active_worker(&self, core: Actor, worker: Actor) -> bool {
        self.k.workers.get(&worker) == Some(&core)
            && self
                .k
                .session_records
                .get(&core)
                .is_some_and(|s| s.status == SessionStatus::Active)
    }

    /// DL.Native.authorized: the host notes switch, no Worker grant.
    fn note_allowed(&self, rev: u64, core: Actor, worker: Actor) -> bool {
        rev % 2 == 1 && self.active_worker(core, worker)
    }

    fn allows_call(&self, rev: u64, call: &Call) -> Result<bool> {
        let Some(job) = self.k.jobs.get(&call.request) else {
            return Ok(false);
        };
        if call.request.children.is_empty() {
            return Ok(false);
        }
        match call.resource {
            0 => Ok(self.note_allowed(rev, call.request.core, job.actor)),
            // DL.Terminal.authorized: an assigned Worker in an active Session.
            crate::terminal::RESOURCE => Ok(self.k.workers.get(&job.actor)
                == Some(&call.request.core)
                && self.terminal.is_some_and(|host| {
                    if serde_json::from_str::<crate::terminal::Invocation>(&call.action)
                        .is_ok_and(|invocation| invocation.output_read().is_some())
                    {
                        crate::terminal::Host::active(self.k, call.request.core)
                    } else {
                        host.ready() && host.allows(self.k, call.request.core)
                    }
                })),
            // DL.AgentBrowser.workerAuthorized: active Worker in an active Session with host bridge.
            crate::native_browser::RESOURCE => {
                Ok(self.active_worker(call.request.core, job.actor) && self.browser_available)
            }
            _ => Ok(false),
        }
    }

    /// DL.AgentDispatchOutbox.inspect. A waiting parent does not consume a
    /// durable row just because no current Actor turn can apply it yet.
    fn inspect_delegation(
        &self,
        core: Actor,
        child: &Request,
        worker: Actor,
        goal: &str,
    ) -> Delegation {
        if child.core != core
            || self.k.workers.get(&worker) != Some(&core)
            || goal.is_empty()
            || self.k.jobs.contains_key(child)
        {
            return Delegation::Reject;
        }
        let Some(parent) = child.parent() else {
            return Delegation::Reject;
        };
        let Some(job) = self
            .k
            .jobs
            .get(&parent)
            .filter(|job| job.actor == core && job.phase.live())
        else {
            return Delegation::Reject;
        };
        let Some(turn) = self
            .k
            .owning_turn(&parent, job)
            .filter(|turn| turn.actor == core)
        else {
            return Delegation::Wait;
        };
        let body = job.body.for_child(goal.to_owned());
        let fact = Event::Delegate(parent, child.clone(), worker, body, turn);
        if self.k.allows(&fact, self) {
            Delegation::Apply(fact)
        } else {
            Delegation::Wait
        }
    }

    fn read_receipt(&self, c: &Call) -> Result<Option<Outcome>> {
        let query = if c.resource == crate::terminal::RESOURCE {
            "SELECT receipt FROM terminal_receipts WHERE invocation=?1"
        } else if c.resource == crate::native_browser::RESOURCE {
            "SELECT receipt FROM browser_receipts WHERE invocation=?1"
        } else {
            "SELECT receipt FROM notes WHERE invocation=?1"
        };
        let text: Option<String> = self
            .db
            .query_row(query, [serde_json::to_string(c)?], |row| row.get(0))
            .optional()?;
        Ok(text.map(|v| serde_json::from_str(&v)).transpose()?)
    }
}
impl Store {
    #[cfg(not(target_family = "wasm"))]
    pub fn open(path: &Path, welcome: WelcomeText) -> Result<Self> {
        let db = Connection::open(path)?;
        Self::configure_disk(&db)?;
        Self::init(
            db,
            Some(config_dir(path)),
            path.parent().map(Path::to_owned),
            welcome,
        )
    }

    #[cfg(target_family = "wasm")]
    pub fn open_web(welcome: WelcomeText) -> Result<Self> {
        use crate::web_vfs::{
            DEFAULT_DB_FILENAME, WebStorageMedium, current_medium, open_sqlite_connection,
        };
        match current_medium() {
            WebStorageMedium::DiskOpfs { .. } => {
                let db = open_sqlite_connection(DEFAULT_DB_FILENAME)?;
                Self::configure_disk(&db)?;
                Self::init(
                    db,
                    Some(PathBuf::from("/opfs")),
                    Some(PathBuf::from("/opfs")),
                    welcome,
                )
            }
            WebStorageMedium::MemoryFallback { .. } => Self::memory(welcome),
        }
    }

    fn configure_disk(db: &Connection) -> Result<()> {
        db.execute_batch(
            "PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;",
        )?;
        Ok(())
    }

    pub fn memory(welcome: WelcomeText) -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA journal_mode=MEMORY;")?;
        Self::init(db, None, None, welcome)
    }

    fn init(
        mut db: Connection,
        config_dir: Option<PathBuf>,
        private_dir: Option<PathBuf>,
        welcome: WelcomeText,
    ) -> Result<Self> {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
        let initialized: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='facts')",
            [],
            |row| row.get(0),
        )?;
        let config = if let Some(dir) = &config_dir {
            AppConfig::load(dir)?
        } else {
            AppConfig::default()
        };
        tx.execute_batch("
            CREATE TABLE IF NOT EXISTS facts(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS feed(pos INTEGER PRIMARY KEY, ref INTEGER NOT NULL UNIQUE REFERENCES facts(id));
            CREATE TABLE IF NOT EXISTS notes(invocation TEXT PRIMARY KEY, content TEXT NOT NULL, receipt TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS terminal_receipts(invocation TEXT PRIMARY KEY, receipt TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS retired_workers(worker INTEGER PRIMARY KEY, core INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS attachments(id INTEGER PRIMARY KEY, content TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS owner_refs(pos INTEGER PRIMARY KEY, ref INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS opencode_sessions(core INTEGER PRIMARY KEY, id TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS inherited_turns(
                core INTEGER NOT NULL, turn_key INTEGER NOT NULL, body TEXT NOT NULL,
                PRIMARY KEY(core, turn_key)
            ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS snapshot_v3(singleton INTEGER PRIMARY KEY CHECK(singleton=1), generation INTEGER NOT NULL, body BLOB NOT NULL);")?;
        tx.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS conversation_fact_core
            ON facts({CONVERSATION_CORE}, id) WHERE {CONVERSATION_FACT};"
        ))?;
        tx.execute_batch(frontend_settings::SCHEMA)?;
        tx.execute_batch(crate::terminal::SCHEMA)?;
        crate::threads::init(&tx)?;
        tx.execute_batch(crate::native_channel::SCHEMA)?;
        tx.execute_batch(crate::command_memory::SCHEMA)?;
        tx.execute_batch(crate::command_review::SCHEMA)?;
        crate::command_review::migrate_legacy_tables(&tx)?;
        crate::command_review::recover_auto(&tx)?;
        tx.execute_batch(crate::native_browser::SCHEMA)?;
        crate::device_federation::init_schema(&tx)?;
        tx.execute_batch(crate::mcp::SCHEMA)?;
        tx.execute_batch(crate::trace::SCHEMA)?;
        tx.execute_batch(crate::assistant_history::SCHEMA)?;
        tx.execute_batch(crate::context_compaction::SCHEMA)?;
        tx.execute_batch(crate::bash_tools::SCHEMA)?;
        tx.execute_batch(crate::agent_routing::SCHEMA)?;
        crate::agent_routing::migrate_mail_scope(&tx)?;
        tx.execute_batch(crate::native_router::SCHEMA)?;
        tx.execute_batch(crate::dispatch_route::SCHEMA)?;
        tx.execute_batch(crate::native_router_read::SCHEMA)?;
        tx.execute_batch(crate::github::SCHEMA)?;
        tx.execute_batch(crate::github::automation::SCHEMA)?;
        tx.execute_batch(crate::github::read::SCHEMA)?;
        crate::github::login::init(&tx)?;
        crate::team::init(&tx)?;
        crate::native_note::init(&tx)?;
        // Retired agent schedule ledger; live schedules remain in agent_timer_schedules.
        tx.execute_batch("DROP TABLE IF EXISTS native_timer_calls;")?;
        tx.execute_batch(crate::native_read::SCHEMA)?;
        tx.execute_batch(crate::native_delegate::SCHEMA)?;
        tx.execute_batch(crate::native_terminal::SCHEMA)?;
        tx.execute_batch(crate::timer::SCHEMA)?;
        crate::timer::ensure_manual_pause(&tx)?;
        let frontend_settings = frontend_settings::load(&tx, config_dir.as_deref())?;
        user_profile::init(&tx)?;
        let user_profile = user_profile::load(&tx, config_dir.is_some())?;
        if !initialized {
            for event in welcome_facts(welcome)? {
                tx.execute(
                    "INSERT INTO facts(body) VALUES (?)",
                    [serde_json::to_string(&event)?],
                )?;
                if event.public() {
                    tx.execute("INSERT INTO feed(ref) VALUES (?)", [tx.last_insert_rowid()])?;
                }
            }
        }
        let (generation, kernel) = read_kernel(&tx)?;
        tx.commit()?;
        Ok(Self {
            db,
            config_dir,
            private_dir,
            terminal: None,
            browser_available: false,
            terminal_mode_changed: false,
            config,
            memory_oauth: BTreeMap::new(),
            frontend_settings,
            user_profile,
            kernel,
            generation,
            foreground: false,
            volatile: Vec::new(),
            session_reasoning: BTreeMap::new(),
        })
    }
    pub fn boundary(&self) -> Boundary<'_> {
        Boundary {
            db: &self.db,
            k: &self.kernel,
            terminal: self.terminal.as_ref(),
            browser_available: self.browser_available,
        }
    }

    pub fn terminal_available(&self) -> bool {
        self.terminal.as_ref().is_some_and(|host| host.ready())
    }

    pub(crate) fn set_browser_available(&mut self, available: bool) {
        self.browser_available = available;
    }

    pub fn terminal_mode(&self, core: Actor) -> Result<TerminalMode> {
        command_review::session_mode(&self.db, core)
    }

    pub fn set_terminal_mode(&mut self, core: Actor, mode: TerminalMode) -> Result<()> {
        ensure!(
            self.foreground && self.active_session(core),
            "Terminal mode can only be changed by the local owner of an active Session"
        );
        command_review::set_session_mode(&self.db, core, mode)?;
        self.terminal_mode_changed = true;
        Ok(())
    }

    pub(crate) fn poll_terminal_probe(&mut self) {
        if let Some(host) = &mut self.terminal
            && host.poll_probe()
        {
            self.terminal_mode_changed = true;
        }
    }

    pub fn pending_command_reviews(&self, core: Actor) -> Result<Vec<PendingCommandReview>> {
        command_review::pending_for_owner(&self.db, core)
    }

    pub fn review_command(
        &mut self,
        core: Actor,
        id: u64,
        decision: CommandReviewDecision,
    ) -> Result<bool> {
        let Some(binding) = self.kernel.session_records.get(&core).map(|s| s.binding) else {
            return Ok(false);
        };
        let active = self.active_session(core);
        let live_workers = &self.kernel.workers;
        let session_records = &self.kernel.session_records;
        let settled = command_review::settle_owner(
            &self.db,
            self.foreground,
            self.kernel.online(),
            active,
            binding,
            core,
            id,
            decision,
            |session, worker| {
                live_workers.get(&worker) == Some(&session)
                    && session_records
                        .get(&session)
                        .is_some_and(|s| s.status == SessionStatus::Active)
            },
        )?;
        if settled {
            self.terminal_mode_changed = true;
        }
        Ok(settled)
    }

    pub(crate) fn stage_command_review(
        &mut self,
        g: u64,
        r: &Request,
        turn: Turn,
        selection: &crate::native_terminal::Selection,
    ) -> Result<GateOutcome> {
        ensure!(
            self.foreground
                && self.generation == g
                && self.kernel.online()
                && !r.children.is_empty()
                && self.kernel.owns(r, turn)
                && crate::team::live(&self.kernel, r, turn.actor),
            "Command review requires an active Worker turn"
        );
        if !selection.invocation.is_bash() {
            return Ok(GateOutcome::ExecuteNow);
        }
        let Some(cmd) = selection
            .invocation
            .arguments
            .get("cmd")
            .and_then(|v| v.as_str())
        else {
            return Ok(GateOutcome::ExecuteNow);
        };
        let binding = self
            .kernel
            .session_records
            .get(&r.core)
            .context("Session not found")?
            .binding;
        if !command_review::needs_review(&self.db, r.core, binding, cmd)? {
            return Ok(GateOutcome::ExecuteNow);
        }
        let mut staged_id = 0;
        self.commit_batch_with(
            g,
            vec![
                Event::WaitFor(r.clone(), command_review::WAIT_REASON.into(), turn),
                Event::EndTurn(turn),
            ],
            |tx| match command_review::stage_review(tx, binding, r, turn, selection)? {
                GateOutcome::Staged(id) => {
                    staged_id = id;
                    Ok(())
                }
                GateOutcome::ExecuteNow => {
                    anyhow::bail!("Command review gate changed concurrently")
                }
            },
        )?;
        Ok(GateOutcome::Staged(staged_id))
    }

    pub(crate) fn next_auto_review(&self) -> Result<Option<(Actor, u64)>> {
        if !self.foreground || !self.kernel.online() || self.config.fast().is_none() {
            return Ok(None);
        }
        command_review::next_pending_auto(&self.db, |core| self.active_session(core))
    }

    pub(crate) fn claim_auto_review(
        &mut self,
        core: Actor,
        id: u64,
    ) -> Result<Option<AutoReviewTicket>> {
        command_review::claim_auto(
            &self.db,
            self.foreground,
            self.kernel.online(),
            self.active_session(core),
            self.config.fast().is_some(),
            self.generation,
            core,
            id,
        )
    }

    pub(crate) fn settle_auto_review(
        &mut self,
        ticket: &AutoReviewTicket,
        verdict: CommandReviewVerdict,
    ) -> Result<bool> {
        let active = self.active_session(ticket.session);
        let binding = self
            .kernel
            .session_records
            .get(&ticket.session)
            .map_or(SessionBinding::Unbound, |s| s.binding);
        let live_workers = &self.kernel.workers;
        let session_records = &self.kernel.session_records;
        let settled = command_review::settle_auto(
            &self.db,
            self.foreground,
            self.kernel.online(),
            active,
            binding,
            self.generation,
            ticket,
            verdict,
            |session, worker| {
                live_workers.get(&worker) == Some(&session)
                    && session_records
                        .get(&session)
                        .is_some_and(|s| s.status == SessionStatus::Active)
            },
        )?;
        if settled {
            self.terminal_mode_changed = true;
        }
        Ok(settled)
    }

    pub(crate) fn threads(&mut self, core: Actor) -> crate::threads::Threads<'_> {
        crate::threads::Threads::new(&mut self.db, &self.kernel, self.foreground, core)
    }

    pub(crate) fn agent_router(&mut self, core: Actor) -> crate::agent_routing::Router<'_> {
        crate::agent_routing::Router {
            db: &mut self.db,
            kernel: &self.kernel,
            core,
            foreground: self.foreground,
            generation: self.generation,
        }
    }

    pub(crate) fn github_db(&mut self) -> &mut Connection {
        &mut self.db
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn github_workspace(&self, core: Actor) -> Option<PathBuf> {
        self.terminal
            .as_ref()?
            .workspace(&self.db, &self.kernel, core)
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn bash_port_dir(&self) -> Option<&Path> {
        self.private_dir.as_deref()
    }

    pub(crate) fn can_open_bash_port(&self) -> bool {
        #[cfg(not(target_family = "wasm"))]
        {
            self.bash_port_dir().is_some()
        }
        #[cfg(target_family = "wasm")]
        {
            self.terminal_available()
        }
    }

    pub(crate) fn active_session(&self, core: Actor) -> bool {
        self.kernel
            .session_records
            .get(&core)
            .is_some_and(|s| s.status == SessionStatus::Active)
    }

    /// DL.AgentCompletion.actorActive: a Worker queue follows its Core
    /// Session's status. Archived Sessions schedule neither roots nor Workers.
    pub(crate) fn active_actor(&self, actor: Actor) -> bool {
        self.active_session(self.kernel.workers.get(&actor).copied().unwrap_or(actor))
    }

    /// DL.AgentWorkerLifecycle.liveWorkerCount: distinct Workers with live
    /// child requests. Completed jobs remain audit history, never capacity.
    pub(crate) fn live_worker_count(&self, core: Actor) -> usize {
        self.kernel
            .jobs
            .iter()
            .filter(|(r, job)| r.core == core && !r.children.is_empty() && job.phase.live())
            .map(|(_, job)| job.actor)
            .collect::<BTreeSet<_>>()
            .len()
    }

    /// DL.AgentWorkerLifecycle.retireReady: no live request remains for this Worker.
    pub(crate) fn worker_retire_ready(&self, worker: Actor) -> bool {
        !self
            .kernel
            .jobs
            .values()
            .any(|job| job.actor == worker && job.phase.live())
    }

    /// DL.AgentWorkerLifecycle.admitDelegation / maxFanOut / maxLiveWorkers.
    pub(crate) fn worker_capacity_error(&self, core: Actor, goals: usize) -> Option<String> {
        use crate::native_delegate::{MAX_GOALS, MAX_LIVE_WORKERS};
        if goals > MAX_GOALS {
            return Some(format!(
                "At most {MAX_GOALS} goals can be delegated at once."
            ));
        }
        let live = self.live_worker_count(core);
        if live.saturating_add(goals) > MAX_LIVE_WORKERS {
            return Some(format!(
                "This Session has {live} live Workers; at most {MAX_LIVE_WORKERS} may run at once. Wait for running tasks to finish before delegating more."
            ));
        }
        None
    }

    pub(crate) fn mcp_db(&self) -> &Connection {
        &self.db
    }

    /// Atomically retire one Session Worker. Its Actor ID, immutable task
    /// history, and already confirmed tool outcomes are not recycled.
    pub(crate) fn delete_worker(&mut self, core: Actor, worker: Actor) -> Result<bool> {
        if !self.foreground
            || !self.kernel.online()
            || !self.active_session(core)
            || self.kernel.workers.get(&worker) != Some(&core)
        {
            return Ok(false);
        }
        let mut events = Vec::new();
        for (r, job) in self
            .kernel
            .jobs
            .range(Request::root(core, 0)..)
            .take_while(|(r, _)| r.core == core)
        {
            if job.actor == worker && job.phase.live() {
                events.push(Event::CancelIntent(r.clone()));
                events.push(Event::Cancel(r.clone()));
            }
        }
        if let Some(turn) = self.kernel.queues.get(&worker).and_then(|q| q.active) {
            events.push(Event::EndTurn(turn));
        }
        self.commit_batch_with(self.generation, events, |tx| {
            tx.execute(
                "INSERT INTO retired_workers(worker,core) VALUES (?1,?2)",
                params![worker as i64, core as i64],
            )?;
            command_review::remove_worker(tx, core, worker)?;
            crate::mcp::remove_worker(tx, core, worker)?;

            crate::threads::remove_worker(tx, core, worker)
        })?;
        self.kernel.workers.remove(&worker);
        self.kernel.queues.remove(&worker);
        Ok(true)
    }

    fn current_call_worker(&self, call: &Call) -> bool {
        self.kernel
            .jobs
            .get(&call.request)
            .is_some_and(|job| self.kernel.workers.get(&job.actor) == Some(&call.request.core))
    }

    fn conversation_ready(&self, core: Actor) -> bool {
        self.kernel
            .queues
            .get(&core)
            .is_some_and(|q| q.active.is_some() || q.pending())
            || self
                .kernel
                .jobs
                .range(Request::root(core, 0)..)
                .take_while(|(r, _)| r.core == core)
                .any(|(r, j)| {
                    r.children.is_empty()
                        && match &j.phase {
                            Phase::Running => true,
                            Phase::Waiting(why) => j
                                .wait
                                .as_ref()
                                .is_some_and(|(turn, _)| self.boundary().satisfied(r, *turn, why)),
                            _ => false,
                        }
                })
    }

    fn idle_writer(&self) -> bool {
        self.foreground && self.kernel.online() && self.config.main().is_some()
    }

    fn worker_inbox_ready(&self, core: Actor, worker: Actor) -> bool {
        self.active_session(core)
            && self.kernel.workers.get(&worker) == Some(&core)
            && !self
                .kernel
                .queues
                .get(&worker)
                .is_some_and(|q| q.active.is_some() || q.pending())
    }

    pub(crate) fn next_worker_delivery(
        &self,
        after: Option<Actor>,
        mut allowed: impl FnMut(Actor) -> bool,
    ) -> Result<Option<(Actor, Actor)>> {
        if !self.idle_writer() {
            return Ok(None);
        }
        use std::ops::Bound::{Excluded, Unbounded};
        for (&worker, &core) in self
            .kernel
            .workers
            .range((after.map_or(Unbounded, Excluded), Unbounded))
        {
            if allowed(worker)
                && self.worker_inbox_ready(core, worker)
                && crate::threads::has_worker_delivery(&self.db, core, worker)?
            {
                return Ok(Some((core, worker)));
            }
        }
        Ok(None)
    }

    pub(crate) fn claim_worker_delivery(
        &mut self,
        core: Actor,
        worker: Actor,
    ) -> Result<Option<(crate::threads::InboxTicket, Vec<crate::ThreadMessage>)>> {
        if !self.idle_writer() || !self.worker_inbox_ready(core, worker) {
            return Ok(None);
        }
        crate::threads::claim_worker(&mut self.db, core, worker, self.generation)
    }

    pub(crate) fn claim_worker_at_boundary(
        &mut self,
        r: &Request,
        turn: Turn,
    ) -> Result<Option<(crate::threads::InboxTicket, Vec<crate::ThreadMessage>)>> {
        if !self.worker_mail_turn(r, turn) {
            return Ok(None);
        }
        crate::threads::claim_worker(&mut self.db, r.core, turn.actor, self.generation)
    }

    pub(crate) fn worker_mail_turn(&self, r: &Request, turn: Turn) -> bool {
        self.foreground
            && self.kernel.online()
            && self.active_session(r.core)
            && self.kernel.owns(r, turn)
            && self
                .kernel
                .jobs
                .get(r)
                .is_some_and(|job| job.phase == Phase::Running)
            && crate::team::live(&self.kernel, r, turn.actor)
    }

    pub(crate) fn finish_worker_task_mail(
        &mut self,
        ticket: crate::threads::InboxTicket,
        r: &Request,
        turn: Turn,
        success: bool,
    ) -> Result<bool> {
        if !self.foreground
            || self.generation != ticket.generation
            || ticket.core != r.core
            || ticket.worker != turn.actor
        {
            return Ok(false);
        }
        let owned = self.worker_mail_turn(r, turn);
        crate::threads::finish_worker(
            &mut self.db,
            ticket,
            owned,
            crate::threads::InboxCompletion::Task(success.then_some(r)),
            &self.kernel,
        )
    }

    pub(crate) fn finish_worker_delivery(
        &mut self,
        ticket: crate::threads::InboxTicket,
        value: Option<&crate::WorkerInboxResult>,
    ) -> Result<bool> {
        if !self.foreground || self.generation != ticket.generation {
            return Ok(false);
        }
        let eligible = self.kernel.online()
            && self.active_session(ticket.core)
            && self.kernel.workers.get(&ticket.worker) == Some(&ticket.core);
        crate::threads::finish_worker(
            &mut self.db,
            ticket,
            eligible,
            crate::threads::InboxCompletion::Detached(value),
            &self.kernel,
        )
    }

    pub(crate) fn next_assessment(&self, after: Option<Actor>) -> Result<Option<(Actor, u64)>> {
        if !self.idle_writer() {
            return Ok(None);
        }
        agent_routing::next_assessment(&self.db, after, |core| self.active_session(core))
    }

    pub(crate) fn claim_assessment(
        &mut self,
        core: Actor,
        id: u64,
    ) -> Result<Option<(AssessmentTicket, Option<agent_routing::Event>)>> {
        if !self.idle_writer() || !self.active_session(core) {
            return Ok(None);
        }
        self.agent_router(core).claim_assessment(id)
    }

    pub(crate) fn finish_assessment(
        &mut self,
        ticket: AssessmentTicket,
        verdict: Assessment,
    ) -> Result<()> {
        self.agent_router(ticket.core)
            .settle_assessment(ticket, verdict)
    }

    pub(crate) fn next_idle_router(&self, after: Option<Actor>) -> Result<Option<Actor>> {
        if !self.idle_writer() {
            return Ok(None);
        }
        agent_routing::next_idle_candidate(&self.db, after, |core| {
            self.active_session(core) && !self.conversation_ready(core)
        })
    }

    pub(crate) fn begin_idle_router(&mut self, core: Actor) -> Result<Option<(IdleTicket, Batch)>> {
        if !self.idle_writer() || !self.active_session(core) || self.conversation_ready(core) {
            return Ok(None);
        }
        self.agent_router(core).begin_idle()
    }

    pub(crate) fn commit_idle_router(
        &mut self,
        ticket: IdleTicket,
        answer: &agent_routing::IdleAnswer,
    ) -> Result<bool> {
        if !self.foreground
            || !self.kernel.online()
            || !self.active_session(ticket.core)
            || self.conversation_ready(ticket.core)
        {
            return Ok(false);
        }
        self.agent_router(ticket.core).commit_idle(ticket, answer)
    }

    pub(crate) fn abandon_idle_router(&mut self, ticket: IdleTicket) -> Result<bool> {
        if !self.foreground || ticket.generation != self.generation {
            return Ok(false);
        }
        agent_routing::abandon_idle_capture(&mut self.db, ticket)
    }

    fn owns_router_core(&self, generation: u64, r: &Request, turn: Turn) -> bool {
        self.foreground
            && self.generation == generation
            && self.kernel.online()
            && r.children.is_empty()
            && turn.actor == r.core
            && self.active_session(r.core)
            && self.kernel.owns(r, turn)
            && self.kernel.jobs[r].phase == Phase::Running
    }

    pub(crate) fn begin_router_core(
        &mut self,
        generation: u64,
        r: &Request,
        turn: Turn,
    ) -> Result<Option<Batch>> {
        if !self.owns_router_core(generation, r, turn) {
            return Ok(None);
        }
        self.agent_router(r.core).begin_core(r)
    }

    pub(crate) fn continue_router_core(
        &mut self,
        generation: u64,
        r: &Request,
        turn: Turn,
    ) -> Result<Option<Batch>> {
        if !self.owns_router_core(generation, r, turn) {
            return Ok(None);
        }
        self.agent_router(r.core).continue_core()
    }

    pub(crate) fn commit_router_core(
        &mut self,
        generation: u64,
        r: &Request,
        turn: Turn,
        epoch: u64,
        plan: &CorePlan,
    ) -> Result<bool> {
        if !self.owns_router_core(generation, r, turn) {
            return Ok(false);
        }
        agent_routing::install_core_plan(&mut self.db, r, epoch, plan)
    }

    pub(crate) fn abandon_router_core(
        &mut self,
        generation: u64,
        core: Actor,
        epoch: u64,
    ) -> Result<()> {
        if !self.foreground || self.generation != generation {
            return Ok(());
        }
        agent_routing::abandon_core_capture(&mut self.db, core, epoch)
    }

    pub(crate) fn commit_router_read(
        &mut self,
        generation: u64,
        r: &Request,
        turn: Turn,
        epoch: u64,
        selection: &crate::native_router_read::Selection,
    ) -> Result<bool> {
        if !self.owns_router_core(generation, r, turn) {
            return Ok(false);
        }
        let staged =
            agent_routing::install_core_read(&mut self.db, &self.kernel, r, epoch, selection)?;
        if !staged {
            // A still-current but now ineligible selection must free its capture.
            agent_routing::abandon_core_capture(&mut self.db, r.core, epoch)?;
        }
        Ok(staged)
    }

    pub(crate) fn channel_offer(&self, g: u64, r: &Request, turn: Turn) -> Result<bool> {
        self.channel_turn(g, r, turn)
    }

    fn channel_turn(&self, g: u64, r: &Request, turn: Turn) -> Result<bool> {
        if r.children.is_empty() {
            return Ok(self.owns_router_core(g, r, turn));
        }
        Ok(self.foreground
            && self.generation == g
            && self.kernel.online()
            && self.kernel.owns(r, turn)
            && self.kernel.jobs[r].phase == Phase::Running
            && crate::team::live(&self.kernel, r, turn.actor)
            && self.idle_task_source(r)?.is_none())
    }

    pub(crate) fn commit_channel(
        &mut self,
        g: u64,
        r: &Request,
        turn: Turn,
        epoch: Option<u64>,
        selection: &crate::native_channel::Selection,
    ) -> Result<crate::native_channel::Commit> {
        use crate::native_channel::Commit;
        if !self.channel_turn(g, r, turn)? || r.children.is_empty() != epoch.is_some() {
            return Ok(Commit::Stale);
        }
        let tx = self.db.transaction()?;
        if let Some(epoch) = epoch
            && !agent_routing::core_capture_current(&tx, r.core, epoch)?
        {
            return Ok(Commit::Stale);
        }
        let access = crate::threads::Access {
            kernel: &self.kernel,
            core: r.core,
        };
        let outcome = crate::native_channel::stage(&tx, access, r, turn.actor, selection)?;
        if outcome == Commit::Applied {
            if let Some(epoch) = epoch {
                agent_routing::acknowledge_core_in(&tx, r.core, epoch)?;
            }
            tx.commit()?;
        }
        Ok(outcome)
    }

    pub(crate) fn apply_router_core(
        &mut self,
        generation: u64,
        r: &Request,
        turn: Turn,
    ) -> Result<bool> {
        if !self.owns_router_core(generation, r, turn) {
            return Ok(false);
        }
        let Some((epoch, plan)) = agent_routing::pending_core_plan(&self.db, r)? else {
            return Ok(false);
        };
        let mut legacy = None;
        let mut linked = None;
        let mut events = match plan {
            CorePlan::Finish(Outcome::Success(answer)) if self.has_live_child(r) => vec![
                Event::Reply(r.clone(), answer, turn),
                Event::WaitFor(r.clone(), ROUTER_MAILBOX_WAIT.into(), turn),
            ],
            CorePlan::Finish(outcome) => self.core_result_events(turn, r, &outcome)?,
            CorePlan::Refresh => vec![Event::WaitFor(r.clone(), ROUTER_MAILBOX_WAIT.into(), turn)],
            CorePlan::FanOut(goals) if crate::native_router::valid_goals(&goals) => {
                let events = self.fan_out_events(r, turn, &goals)?;
                legacy = Some(crate::dispatch_route::legacy_children(r, &goals, &events)?);
                events
            }
            CorePlan::FanOut(_) => self.core_result_events(
                turn,
                r,
                &Outcome::Failure(crate::dispatch_route::INVALID_LEGACY.into()),
            )?,
            CorePlan::NativeFanOut(decision) => {
                ensure!(
                    crate::native_router::valid_goals(&decision.goals),
                    "Invalid persisted native Router plan"
                );
                let events = self.fan_out_events(r, turn, &decision.goals)?;
                let children = events
                    .iter()
                    .filter_map(|e| match e {
                        Event::Delegate(_, child, _, _, _) => Some(child.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                linked = Some((children, decision.titles));
                events
            }
        };
        events.push(Event::EndTurn(turn));
        self.commit_batch_with(generation, events, |tx| {
            agent_routing::settle_core_plan(tx, r, epoch)?;
            if let Some((children, titles)) = linked {
                crate::native_router::link(tx, r, epoch, &children)?;
                if let Some(titles) = titles {
                    crate::native_delegate::bind_titles(tx, &children, &titles)?;
                }
            }
            if let Some(children) = legacy {
                crate::dispatch_route::record_legacy(tx, r, epoch, &children)?;
            }
            Ok(())
        })?;
        Ok(true)
    }

    pub(crate) fn apply_router_local(
        &mut self,
        generation: u64,
        key: crate::agent_routing::ActionKey,
    ) -> Result<Option<crate::agent_routing::LocalResult>> {
        self.apply_router_head(generation, key)
    }

    pub(crate) fn next_router_local(
        &self,
        after: Option<Actor>,
    ) -> Result<Option<agent_routing::ActionKey>> {
        if !self.foreground {
            return Ok(None);
        }
        use agent_routing::Decision;
        let boundary = self.boundary();
        agent_routing::next_local_head(&self.db, after, false, |core, decision| {
            self.active_session(core)
                && match decision {
                    Decision::Read(_) => true,
                    Decision::Delegate {
                        request,
                        worker,
                        goal,
                    } => {
                        self.kernel.online()
                            && !matches!(
                                boundary.inspect_delegation(core, request, *worker, goal),
                                Delegation::Wait
                            )
                    }
                    Decision::Tell { .. } => false,
                    Decision::IdleDispatch { .. } => {
                        self.idle_writer()
                            && !self.conversation_ready(core)
                            && self.worker_capacity_error(core, 1).is_none()
                    }
                }
        })
    }

    pub(crate) fn next_notice(
        &self,
        after: Option<Actor>,
    ) -> Result<Option<agent_routing::ActionKey>> {
        if !self.foreground || !self.kernel.online() {
            return Ok(None);
        }
        agent_routing::next_local_head(&self.db, after, true, |core, decision| {
            self.active_session(core)
                && matches!(decision, agent_routing::Decision::Tell { text, .. } if !text.is_empty())
        })
    }

    pub(crate) fn deliver_conversation_notice(
        &mut self,
        permit: &agent_routing::NoticePermit,
    ) -> Result<bool> {
        if !self.foreground || self.generation != permit.issue_fence {
            return Ok(false);
        }
        agent_routing::confirm_conversation_notice(&mut self.db, permit)
    }

    pub(crate) fn conversation_notices(
        &self,
        core: Actor,
        after: Option<agent_routing::ActionKey>,
        limit: u32,
    ) -> Result<Vec<agent_routing::ConversationNotice>> {
        let mut rows = Vec::new();
        self.visit_conversation_notices(core, after, limit, |row| {
            rows.push(row);
            Ok(true)
        })?;
        Ok(rows)
    }

    pub(crate) fn visit_conversation_notices(
        &self,
        core: Actor,
        after: Option<agent_routing::ActionKey>,
        limit: u32,
        visit: impl FnMut(agent_routing::ConversationNotice) -> Result<bool>,
    ) -> Result<()> {
        if !self.kernel.session_records.contains_key(&core) {
            return Ok(());
        }
        agent_routing::visit_conversation_notices(&self.db, core, after, limit, visit)
    }

    pub(crate) fn router_read_context(
        &self,
        core: Actor,
    ) -> Result<Vec<agent_routing::ReadReceipt>> {
        if !self.foreground || !self.active_session(core) {
            return Ok(Vec::new());
        }
        agent_routing::read_context(&self.db, core)
    }

    fn apply_router_head(
        &mut self,
        generation: u64,
        key: agent_routing::ActionKey,
    ) -> Result<Option<agent_routing::LocalResult>> {
        use crate::{
            ThreadPrincipal,
            agent_routing::{self, Decision, LocalResult},
            threads,
        };
        if generation != self.generation
            || !self.foreground
            || !self
                .kernel
                .session_records
                .get(&key.core)
                .is_some_and(|row| row.status == SessionStatus::Active)
        {
            return Ok(None);
        }
        let Some(row) = agent_routing::head_action(&self.db, key.core)? else {
            return Ok(None);
        };
        if row.key != key {
            return Ok(None);
        }
        if let Decision::IdleDispatch { event, goal } = row.decision {
            return self.apply_idle_dispatch(generation, key, event, goal);
        }
        let tx = self.db.transaction()?;
        let Some(row) = agent_routing::head_action(&tx, key.core)? else {
            return Ok(None);
        };
        if row.key != key {
            return Ok(None);
        }
        let access = threads::Access {
            kernel: &self.kernel,
            core: key.core,
        };
        let (event, result) = match row.decision {
            Decision::Read(link) => {
                let observation = threads::resolve_in(&tx, access, ThreadPrincipal::Router, &link)?;
                (
                    None,
                    if crate::native_router_read::linked(&tx, key)? {
                        LocalResult::NativeRead(observation)
                    } else {
                        LocalResult::Read(observation)
                    },
                )
            }
            Decision::Delegate {
                request,
                worker,
                goal,
            } => {
                if !self.kernel.online() {
                    return Ok(None);
                }
                let boundary = Boundary {
                    db: &tx,
                    k: &self.kernel,
                    terminal: self.terminal.as_ref(),
                    browser_available: self.browser_available,
                };
                match boundary.inspect_delegation(key.core, &request, worker, &goal) {
                    Delegation::Wait => return Ok(None),
                    Delegation::Reject => (None, LocalResult::DelegationRejected),
                    Delegation::Apply(fact) => (Some(fact), LocalResult::Delegated(request)),
                }
            }
            Decision::Tell { .. } => return Ok(None),
            Decision::IdleDispatch { .. } => return Ok(None),
        };
        if let Some(event) = &event {
            for fact in self.volatile.iter().chain(std::iter::once(event)) {
                tx.execute(
                    "INSERT INTO facts(body) VALUES (?)",
                    [serde_json::to_string(fact)?],
                )?;
                if fact.public() {
                    tx.execute("INSERT INTO feed(ref) VALUES (?)", [tx.last_insert_rowid()])?;
                }
            }
        }
        agent_routing::local_settle(&tx, key, &result)?;
        tx.commit()?;
        if let Some(event) = event {
            self.volatile.clear();
            self.kernel.apply(&event);
        }
        Ok(Some(result))
    }

    fn apply_idle_dispatch(
        &mut self,
        generation: u64,
        key: agent_routing::ActionKey,
        event: u64,
        goal: String,
    ) -> Result<Option<agent_routing::LocalResult>> {
        if !self.idle_writer() || self.conversation_ready(key.core) {
            return Ok(None);
        }
        if self.worker_capacity_error(key.core, 1).is_some() {
            return Ok(None);
        }
        let root = Request::root(key.core, self.kernel.length);
        let child = root.child(0);
        let worker = self
            .kernel
            .highest
            .checked_add(1)
            .context("Actor ID exhausted")?;
        let t = Turn {
            actor: key.core,
            slot: self.kernel.queues.get(&key.core).map_or(0, Queue::tail),
            epoch: self
                .kernel
                .length
                .checked_add(1)
                .context("Actor turn epochs exhausted")?,
        };
        let facts = vec![
            Event::CommitInput(
                key.core,
                root.key,
                "Background event dispatch".to_owned().into(),
            ),
            Event::Tick(key.core),
            Event::Spawn(key.core, worker),
            Event::Delegate(root.clone(), child.clone(), worker, goal.into(), t),
            Event::WaitFor(root, "child".into(), t),
            Event::EndTurn(t),
        ];
        self.commit_batch_with(generation,facts, |tx| {
            let head = agent_routing::head_action(tx,key.core)?.context("Missing pending idle dispatch")?;
            ensure!(head.key == key && matches!(head.decision,agent_routing::Decision::IdleDispatch { event:id,.. } if id == event)
                && agent_routing::committed_idle_source(tx,key,event)?, "Idle dispatch no longer matches its committed batch");
            agent_routing::register_idle_task(tx,key,event,&child)
        })?;
        Ok(Some(agent_routing::LocalResult::Delegated(child)))
    }

    pub(crate) fn idle_task_source(
        &self,
        request: &Request,
    ) -> Result<Option<agent_routing::Event>> {
        agent_routing::idle_task_source(&self.db, request)
    }

    pub(crate) fn router_read_offer(&self, r: &Request) -> Result<Vec<crate::ThreadLink>> {
        if !crate::native_router_read::available(&self.db, r, None)? {
            return Ok(Vec::new());
        }
        crate::native_read::known_links(&self.db, &self.kernel, r, crate::ThreadPrincipal::Router)
    }

    fn thread_read_available(&self, g: u64, r: &Request, turn: Turn) -> Result<bool> {
        Ok(self.foreground
            && self.generation == g
            && self.kernel.online()
            && self.kernel.owns(r, turn)
            && crate::team::live(&self.kernel, r, turn.actor)
            && self.idle_task_source(r)?.is_none())
    }

    pub(crate) fn thread_read_offer(
        &self,
        g: u64,
        r: &Request,
        turn: Turn,
    ) -> Result<Vec<crate::ThreadMessageId>> {
        if !self.thread_read_available(g, r, turn)? {
            return Ok(Vec::new());
        }
        Ok(crate::native_read::known_links(
            &self.db,
            &self.kernel,
            r,
            crate::ThreadPrincipal::Worker(turn.actor),
        )?
        .into_iter()
        .filter_map(|link| match link {
            crate::ThreadLink::Message(id) => Some(id),
            _ => None,
        })
        .collect())
    }

    pub(crate) fn read_native_thread(
        &mut self,
        g: u64,
        r: &Request,
        turn: Turn,
        selection: &crate::native_read::Selection,
    ) -> Result<bool> {
        if !self.thread_read_available(g, r, turn)? {
            return Ok(false);
        }
        let tx = self.db.transaction()?;
        let recorded = crate::native_read::stage(&tx, &self.kernel, r, turn.actor, selection)?;
        tx.commit()?;
        Ok(recorded)
    }

    pub(crate) fn delegate_offer(
        &self,
        g: u64,
        r: &Request,
        source: Turn,
        selection: Option<&crate::native_delegate::Selection>,
    ) -> Result<bool> {
        Ok(self.foreground
            && self.generation == g
            && self.kernel.online()
            && self.kernel.owns(r, source)
            && self
                .kernel
                .jobs
                .get(r)
                .is_some_and(|j| j.phase == Phase::Running)
            && crate::team::live(&self.kernel, r, source.actor)
            && self.idle_task_source(r)?.is_none()
            && self
                .worker_capacity_error(
                    r.core,
                    selection.map_or(1, |selection| selection.goals.len()),
                )
                .is_none()
            && crate::native_delegate::available(&self.db, r, source, selection)?)
    }

    pub(crate) fn delegate_native(
        &mut self,
        g: u64,
        r: &Request,
        source: Turn,
        selection: &crate::native_delegate::Selection,
    ) -> Result<bool> {
        if !crate::native_delegate::admitted_goals(&selection.goals)
            || self
                .worker_capacity_error(r.core, selection.goals.len())
                .is_some()
            || !self.delegate_offer(g, r, source, Some(selection))?
        {
            return Ok(false);
        }
        let mut worker = self.kernel.highest;
        let mut key = 0_u64;
        let goals = &selection.goals;
        let mut children = Vec::with_capacity(goals.len());
        let mut events = Vec::with_capacity(goals.len() * 2 + 2);
        for goal in goals {
            if !children.is_empty() {
                key = key.checked_add(1).context("Child key exhausted")?;
            }
            while self.kernel.jobs.contains_key(&r.child(key)) {
                key = key.checked_add(1).context("Child key exhausted")?;
            }
            worker = worker.checked_add(1).context("Actor ID exhausted")?;
            let child = r.child(key);
            let body = self.kernel.jobs[r].body.for_child(goal.clone());
            events.push(Event::Spawn(r.core, worker));
            events.push(Event::Delegate(
                r.clone(),
                child.clone(),
                worker,
                body,
                source,
            ));
            children.push(child);
        }
        events.push(Event::WaitFor(r.clone(), "child".into(), source));
        events.push(Event::EndTurn(source));
        self.commit_batch_with(g, events, |tx| {
            crate::native_delegate::bind(tx, r, source, &children, selection)
        })?;
        Ok(true)
    }

    pub(crate) fn may_create_team(&self, request: &Request, source: Turn) -> Result<bool> {
        Ok(self.foreground
            && self.kernel.online()
            && self.kernel.owns(request, source)
            && crate::team::live(&self.kernel, request, source.actor)
            && self.idle_task_source(request)?.is_none())
    }

    pub(crate) fn create_team(
        &mut self,
        generation: u64,
        request: &Request,
        source: Turn,
        selection: &crate::team::Selection,
    ) -> Result<bool> {
        if generation != self.generation
            || !self.may_create_team(request, source)?
            || crate::team::conflicts(&self.db, request, source, &selection.correlation)?
        {
            return Ok(false);
        }
        self.commit_batch_with(
            generation,
            vec![
                Event::WaitFor(request.clone(), crate::team::WAIT_REASON.into(), source),
                Event::EndTurn(source),
            ],
            |tx| crate::team::create(tx, request, source, selection),
        )?;
        Ok(true)
    }

    pub(crate) fn settle_team_member(
        &mut self,
        ticket: &crate::team::Ticket,
        result: &crate::team::MemberResult,
    ) -> Result<()> {
        if !self.foreground || self.generation != ticket.generation {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        if !crate::team::waiting(&self.kernel, &ticket.request, ticket.source) {
            return Ok(());
        }
        crate::team::settle(&tx, ticket, result)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn finish_idle_task(
        &mut self,
        g: u64,
        r: &Request,
        t: Turn,
        outcome: Outcome,
    ) -> Result<()> {
        let dest = self
            .kernel
            .destination(r)
            .context("Background task has no destination")?;
        self.commit_fact_batch(
            g,
            vec![
                Event::Publish(r.clone(), dest, Notice::Result(outcome), t),
                Event::EndTurn(t),
            ],
            false,
            |_| Ok(()),
        )
    }

    pub fn configure_terminal(&mut self, options: crate::TerminalOptions) -> Result<()> {
        let host = crate::terminal::Host::new(options, self.private_dir.as_deref())?;
        self.install_terminal(host);
        Ok(())
    }

    #[cfg(target_os = "android")]
    pub(crate) fn configure_android_terminal(
        &mut self,
        options: crate::AndroidTerminalOptions,
    ) -> Result<()> {
        let host = crate::terminal::Host::new_android(options, self.private_dir.as_deref())?;
        self.install_terminal(host);
        Ok(())
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn configure_wasm_terminal(
        &mut self,
        options: crate::terminal::wasm_linux::WasmTerminalOptions,
    ) -> Result<crate::terminal::wasm_linux::Guest> {
        let host = crate::terminal::Host::new_wasm(options)?;
        let guest = host.wasm_guest().clone();
        self.install_terminal(host);
        Ok(guest)
    }

    fn install_terminal(&mut self, host: crate::terminal::Host) {
        self.terminal_mode_changed = true;
        self.terminal = Some(host);
    }
    pub fn save_config(&mut self, mut config: AppConfig) -> Result<()> {
        config.retain_fast_model();
        config.validate()?;
        if let Some(dir) = &self.config_dir {
            config.save(dir)?;
        } else {
            self.memory_oauth.retain(|name, _| {
                self.config
                    .providers
                    .get(name)
                    .zip(config.providers.get(name))
                    .is_some_and(|(old, new)| {
                        old.kind() == new.kind() && old.oauth_file() == new.oauth_file()
                    })
            });
            for (name, provider) in &config.providers {
                if let Some(file) = provider.oauth_file() {
                    self.memory_oauth
                        .entry(name.clone())
                        .or_insert_with(|| OAuthBinding::memory(Some(file.into()), None));
                }
            }
        }
        self.config = config;
        Ok(())
    }
    pub(crate) fn oauth_binding(&self, name: &str, kind: ProviderKind) -> Option<OAuthBinding> {
        let provider = self
            .config
            .providers
            .get(name)
            .filter(|provider| provider.kind() == kind)?;
        if self.config_dir.is_some() {
            provider
                .oauth_file()
                .map(|path| OAuthBinding::File(path.into()))
        } else {
            self.memory_oauth.get(name).cloned()
        }
    }

    pub(crate) fn fresh_inference_session(&self) -> Result<String> {
        Ok(crate::opencode_identity::session_id())
    }
    pub(crate) fn open_code_inference_session(&self, core: Actor) -> Result<String> {
        if let Some(id) = self
            .db
            .query_row(
                "SELECT id FROM opencode_sessions WHERE core=?1",
                [core],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        {
            if open_code_session_shape(&id) {
                return Ok(id);
            }
            let id = crate::opencode_identity::session_id();
            self.db.execute(
                "UPDATE opencode_sessions SET id=?1 WHERE core=?2",
                params![id, core],
            )?;
            return Ok(id);
        }
        let id = crate::opencode_identity::session_id();
        self.db.execute(
            "INSERT INTO opencode_sessions(core,id) VALUES (?1,?2)",
            params![core, id],
        )?;
        Ok(id)
    }

    pub(crate) fn save_oauth_binding(
        &mut self,
        mut config: AppConfig,
        name: &str,
        kind: ProviderKind,
        stored: StoredCredential,
    ) -> Result<()> {
        let provider = config
            .providers
            .get(name)
            .context("provider is not configured")?;
        ensure!(
            kind.device_oauth() && provider.kind() == kind,
            "authorization is for another provider kind"
        );
        if let Some(dir) = &self.config_dir {
            config.validate()?;
            #[cfg(not(target_family = "wasm"))]
            {
                let dir = dir.join("oauth");
                std::fs::create_dir_all(&dir)?;
                let mut file = tempfile::Builder::new()
                    .prefix("login-")
                    .suffix(".json")
                    .tempfile_in(dir)?;
                serde_json::to_writer(file.as_file_mut(), &stored)?;
                file.as_file().sync_all()?;
                let (file, path) = file.keep().map_err(|error| error.error)?;
                drop(file);
                let result = config
                    .configure_auth_file(name, path.to_string_lossy().into_owned())
                    .and_then(|()| self.save_config(config));
                if result.is_err() {
                    let _ = std::fs::remove_file(path);
                }
                result
            }
            #[cfg(target_family = "wasm")]
            {
                let nonce = crate::device_federation::random_bytes::<16>()?;
                let mut hex = String::with_capacity(32);
                for b in nonce {
                    use std::fmt::Write as _;
                    let _ = write!(&mut hex, "{b:02x}");
                }
                let path = dir.join("oauth").join(format!("login-{hex}.json"));
                crate::provider_auth::write_credential(&path, &stored)?;
                let key = crate::provider_auth::web_oauth_key(&path)?;
                let result = config
                    .configure_auth_file(name, path.to_string_lossy().into_owned())
                    .and_then(|()| self.save_config(config));
                if result.is_err() {
                    let _ = crate::web_vfs::remove_config_file(&key);
                }
                result
            }
        } else {
            // Replacing an explicitly selected file switches the source to
            // memory. Do not leave a reference which shadows the new account.
            if provider.oauth_file().is_some() || kind == ProviderKind::GithubCopilot {
                config.configure_auth_file(name, String::new())?;
            }
            self.save_config(config)?;
            self.memory_oauth
                .insert(name.to_owned(), OAuthBinding::memory(None, Some(stored)));
            Ok(())
        }
    }
    pub fn update_frontend_settings(
        &mut self,
        patch: FrontendSettingsUpdate,
    ) -> Result<FrontendSettings> {
        let next = self.frontend_settings.apply(patch)?;
        if self.config_dir.is_some() {
            frontend_settings::commit(&mut self.db, next)
                .context("Failed to commit frontend settings")?;
        }
        self.frontend_settings = next;
        Ok(next)
    }
    pub fn update_user_profile(&mut self, patch: UserProfileUpdate<'_>) -> Result<UserProfile> {
        let next = self.user_profile.apply(patch)?;
        if self.config_dir.is_some() {
            user_profile::commit(&mut self.db, &next)
                .context("Failed to commit the user profile")?;
        }
        self.user_profile = next.clone();
        Ok(next)
    }
    pub fn activate(&mut self) -> Result<()> {
        if !self.foreground {
            let generation = self.next_generation()?;
            self.append(Event::Restart)?;
            self.generation = generation;
            self.foreground = true;
        }
        Ok(())
    }

    fn next_generation(&self) -> Result<u64> {
        self.generation
            .checked_add(1)
            .filter(|g| *g <= i64::MAX as u64)
            .context("Execution generations exhausted")
    }

    pub(crate) fn create_timer(
        &self,
        core: Actor,
        schedule: crate::timer::Schedule,
    ) -> Result<u64> {
        ensure!(
            self.active_session(core),
            "Timer requires an active Session"
        );
        crate::timer::create(&self.db, core, schedule)
    }

    pub(crate) fn cancel_timer(&self, core: Actor, id: u64) -> Result<bool> {
        if !self.kernel.session_records.contains_key(&core) {
            return Ok(false);
        }
        crate::timer::cancel(&self.db, core, id)
    }

    pub(crate) fn timer_due(&self) -> bool {
        self.kernel.online()
            && crate::timer::utc_ms()
                .and_then(|now| crate::timer::due(&self.db, now))
                .unwrap_or(false)
    }

    pub(crate) fn pump_timers(&mut self) -> Result<bool> {
        if !self.kernel.online() || !self.foreground {
            return Ok(false);
        }
        let now = crate::timer::utc_ms()?;
        if !crate::timer::due(&self.db, now)? {
            return Ok(false);
        }
        let tx = self.db.transaction()?;
        let changed = crate::timer::commit(&tx, &self.kernel, now)?;
        tx.commit()?;
        Ok(changed)
    }

    pub fn suspend(&mut self) {
        self.foreground = false;
    }
    pub fn checkpoint(&self) -> Result<()> {
        if self.volatile.is_empty() {
            self.db.execute(
                "INSERT OR REPLACE INTO snapshot_v3 VALUES(1,?,?)",
                params![self.generation, encode_checkpoint(&self.kernel)?],
            )?;
        }
        Ok(())
    }
    pub fn dispatch(&mut self, g: u64, e: Event) -> Result<()> {
        ensure!(
            self.foreground && self.generation == g,
            "Stale execution turn"
        );
        ensure!(
            !matches!(e, Event::Restart) && self.kernel.allows(&e, &self.boundary()),
            "Operation not allowed in the current state"
        );
        if let Event::DeviceReply(call, _) | Event::Receive(call, _) | Event::ReceiptAck(call, _) =
            &e
        {
            ensure!(
                self.current_call_worker(call),
                "Receipt belongs to an unavailable Worker"
            );
        }
        if let Event::Tick(actor) = &e
            && let Some(core) = self.kernel.workers.get(actor)
        {
            ensure!(
                !crate::threads::worker_claimed(&self.db, *core, *actor)?,
                "Worker owns a Thread inbox delivery"
            );
        }
        if matches!(e, Event::CancelIntent(_)) {
            self.kernel.apply(&e);
            self.volatile.push(e);
            Ok(())
        } else {
            self.append(e)
        }
    }
    fn append(&mut self, e: Event) -> Result<()> {
        self.append_with_history(e, None)
    }

    fn append_with_history(
        &mut self,
        e: Event,
        history: Option<(Actor, &[InheritedTurn])>,
    ) -> Result<()> {
        let json = serde_json::to_string(&e)?;
        let tx = self.db.transaction()?;
        for old in &self.volatile {
            tx.execute(
                "INSERT INTO facts(body) VALUES (?)",
                [serde_json::to_string(old)?],
            )?;
        }
        tx.execute("INSERT INTO facts(body) VALUES (?)", [json])?;
        if e.public() {
            tx.execute("INSERT INTO feed(ref) VALUES (?)", [tx.last_insert_rowid()])?;
        }
        if let Some((core, turns)) = history {
            let mut insert = tx.prepare("INSERT INTO inherited_turns VALUES(?,?,?)")?;
            for turn in turns {
                insert.execute(params![core, turn.key, serde_json::to_string(turn)?])?;
            }
        }
        if matches!(e, Event::Restart) {
            crate::agent_routing::recover(&tx)?;
            crate::threads::recover_worker_claims(&tx)?;
            command_review::recover_auto(&tx)?;
            crate::mcp::recover(&tx)?;
        }
        crate::agent_routing::stage_owner_ingress(&tx, &self.kernel, self.kernel.length, &e)?;
        tx.commit()?;
        self.volatile.clear();
        self.kernel.apply(&e);
        Ok(())
    }

    pub(crate) fn inherited_through(&self, core: Actor, key: u64) -> Result<Vec<InheritedTurn>> {
        self.read_inherited(
            "SELECT body FROM inherited_turns WHERE core=?1 AND turn_key<=?2 ORDER BY turn_key",
            core,
            key.min(i64::MAX as u64),
        )
    }

    /// `Fork.inheritedContext`: the Provider projection compresses the prefix,
    /// without changing the underlying transcript.
    pub(crate) fn inherited_context(&self, core: Actor) -> Result<Vec<InheritedTurn>> {
        let mut stmt = self.db.prepare_cached(
            "SELECT body FROM inherited_turns WHERE core=?1 ORDER BY turn_key DESC",
        )?;
        stmt.query_map([core], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }

    fn read_inherited(&self, query: &str, core: Actor, bound: u64) -> Result<Vec<InheritedTurn>> {
        let mut stmt = self.db.prepare_cached(query)?;
        stmt.query_map(params![core, bound], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }

    pub(crate) fn fork_session(
        &mut self,
        g: u64,
        source: Actor,
        point: ForkPoint,
    ) -> Result<Actor> {
        ensure!(
            self.foreground && self.generation == g,
            "Stale execution turn"
        );
        let session = self
            .kernel
            .session_records
            .get(&source)
            .context("Session not found")?;
        ensure!(
            session.status == SessionStatus::Active,
            "Cannot fork an archived session"
        );
        let fresh = self
            .kernel
            .highest
            .checked_add(1)
            .context("Session IDs exhausted")?;
        let event = Event::NewSession(fresh, session.binding);
        ensure!(
            self.kernel.allows(&event, &self.boundary()),
            "Fork not allowed in the current state"
        );
        let bound = match point.key() {
            TurnKey::Inherited(k) => k,
            TurnKey::Local(_) => i64::MAX as u64,
        };
        let inherited = self.inherited_through(source, bound)?;
        let turns = fork::through(&self.kernel, source, inherited, point)
            .context("Fork message is no longer visible")?;
        self.append_with_history(event, Some((fresh, &turns)))?;
        Ok(fresh)
    }

    pub fn turn_attachment(&self, core: Actor, point: ForkPoint, id: u64) -> Result<String> {
        ensure!(
            self.kernel.session_records.contains_key(&core),
            "Session not found"
        );
        match point {
            ForkPoint::Owner {
                key: TurnKey::Inherited(k),
                ..
            }
            | ForkPoint::Agent {
                key: TurnKey::Inherited(k),
                ..
            } => {
                let turns = self.inherited_through(core, k)?;
                let body =
                    fork::inherited_body(&turns, point).context("Inherited message not found")?;
                ensure!(
                    body.attachments.contains(&id),
                    "Attachment does not belong to this message"
                );
                self.attachment(id)
            }
            ForkPoint::Owner {
                key: TurnKey::Local(k),
                ordinal,
            } => {
                let r = Request::root(core, k);
                ensure!(!self.kernel.superseded(&r), "Message not found");
                let job = self.kernel.jobs.get(&r).context("Task not found")?;
                let body = if ordinal == 0 {
                    &job.body
                } else {
                    job.inbox.get(ordinal - 1).context("Follow-up not found")?
                };
                ensure!(
                    body.attachments.contains(&id),
                    "Attachment does not belong to this message"
                );
                self.attachment(id)
            }
            ForkPoint::Agent {
                key: TurnKey::Local(k),
                ordinal,
            } => {
                let r = Request::root(core, k);
                ensure!(!self.kernel.superseded(&r), "Message not found");
                let job = self.kernel.jobs.get(&r).context("Task not found")?;
                let body = job.answers.get(ordinal).context("Reply not found")?;
                ensure!(
                    body.attachments.contains(&id),
                    "Attachment does not belong to this message"
                );
                self.attachment(id)
            }
        }
    }

    pub fn export_fork_transcript(
        &self,
        source: Actor,
        point: ForkPoint,
    ) -> Result<crate::device_federation::ExportedTranscript> {
        let session = self
            .kernel
            .session_records
            .get(&source)
            .context("Session not found")?;
        ensure!(
            session.status == SessionStatus::Active,
            "Cannot fork an archived session"
        );
        let bound = match point.key() {
            TurnKey::Inherited(k) => k,
            TurnKey::Local(_) => i64::MAX as u64,
        };
        let inherited = self.inherited_through(source, bound)?;
        let sliced = fork::through(&self.kernel, source, inherited, point)
            .context("Fork message is no longer visible")?;
        let mut turns = Vec::with_capacity(sliced.len());
        for turn in &sliced {
            let exported = crate::device_federation::export_inherited_turn(
                |id| self.attachment(id).ok(),
                turn,
            )
            .context("Could not export message or attachment in fork transcript")?;
            turns.push(exported);
        }
        let out = crate::device_federation::ExportedTranscript {
            version: crate::device_federation::FORMAT_VERSION,
            title: crate::device_federation::export_title(&session.title, source),
            turns,
        };
        ensure!(
            crate::device_federation::valid_exported_transcript(&out),
            "Exported fork transcript is empty or invalid"
        );
        Ok(out)
    }

    pub fn import_fork_transcript(
        &mut self,
        g: u64,
        transcript: crate::device_federation::ExportedTranscript,
        target_binding: SessionBinding,
        title: Option<String>,
    ) -> Result<Actor> {
        ensure!(
            self.foreground && self.generation == g,
            "Stale execution turn"
        );
        ensure!(
            crate::device_federation::valid_exported_transcript(&transcript),
            "Invalid exported fork transcript"
        );
        if let SessionBinding::Folder(project_id) = target_binding {
            ensure!(
                self.kernel.projects.contains_key(&project_id),
                "Target project folder not found"
            );
        }
        let fresh = self
            .kernel
            .highest
            .checked_add(1)
            .context("Session IDs exhausted")?;
        let resolved_title = title
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| transcript.title.clone());
        let events = vec![
            Event::NewSession(fresh, target_binding),
            Event::RenameSession(fresh, resolved_title),
        ];
        self.commit_batch_with(g, events, |tx| {
            let turns = crate::device_federation::materialize_turns(
                |content| {
                    ensure!(!content.is_empty(), "Imported attachment cannot be empty");
                    tx.execute("INSERT INTO attachments(content) VALUES (?1)", [content])?;
                    Ok(tx.last_insert_rowid() as u64)
                },
                &transcript.turns,
            )?;
            let mut insert = tx.prepare("INSERT INTO inherited_turns VALUES(?,?,?)")?;
            for turn in &turns {
                insert.execute(params![fresh, turn.key, serde_json::to_string(turn)?])?;
            }
            Ok(())
        })?;
        Ok(fresh)
    }
    /// seek by cursor, never OFFSET. Position 1 is the first unconsumed row at cursor 0.
    pub fn page(&self, cursor: u64, requested: u32, cap: u32) -> Result<Vec<u64>> {
        let mut stmt = self
            .db
            .prepare_cached("SELECT ref FROM feed WHERE pos>? ORDER BY pos LIMIT ?")?;
        Ok(stmt
            .query_map(params![cursor, requested.min(cap)], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// ActorBoundary.transcriptOrder. Seek only this session's conversation facts.
    pub(crate) fn conversation_order(
        &self,
        core: Actor,
    ) -> Result<Vec<crate::ConversationMessage>> {
        use crate::ConversationMessage::{Owner, Reply};
        let mut q = self.db.prepare_cached(&format!(
            "SELECT body FROM facts
            WHERE ({CONVERSATION_FACT}) AND {CONVERSATION_CORE}=?1 ORDER BY id"
        ))?;
        let mut owners = std::collections::BTreeMap::<u64, usize>::new();
        let mut answers = std::collections::BTreeMap::<u64, usize>::new();
        let mut out = Vec::new();
        for body in q.query_map([core], |row| row.get::<_, String>(0))? {
            let event = serde_json::from_str(&body?)?;
            let r = match &event {
                Event::Accept(_, _, _, r) | Event::Follow(r, ..) | Event::Reply(r, ..) => r,
                _ => continue,
            };
            if !r.children.is_empty() || self.kernel.superseded(r) {
                continue;
            }
            match event {
                Event::Accept(..) => {
                    if let std::collections::btree_map::Entry::Vacant(slot) = owners.entry(r.key) {
                        out.push(Owner(r.key, 0));
                        slot.insert(1);
                    }
                }
                Event::Follow(..) => {
                    if let Some(ordinal) = owners.get_mut(&r.key) {
                        out.push(Owner(r.key, *ordinal));
                        *ordinal += 1;
                    }
                }
                Event::Reply(..) => {
                    if owners.contains_key(&r.key) {
                        let ordinal = answers.entry(r.key).or_default();
                        out.push(Reply(r.key, *ordinal));
                        *ordinal += 1;
                    }
                }
                _ => unreachable!(),
            }
        }
        Ok(out)
    }
    pub fn feed_len(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT COALESCE(MAX(pos),0) FROM feed", [], |r| r.get(0))?)
    }
    pub fn cursor(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT COALESCE(MAX(pos),0) FROM owner_refs", [], |r| {
                r.get(0)
            })?)
    }
    pub fn project(&mut self, start: u64) -> Result<Vec<u64>> {
        let refs = self.page(start, 64, 64)?;
        let tx = self.db.transaction()?;
        let pos: u64 = tx.query_row("SELECT COALESCE(MAX(pos),0) FROM owner_refs", [], |r| {
            r.get(0)
        })?;
        ensure!(pos == start, "Projection cursor has advanced");
        if !refs.is_empty() {
            {
                let mut insert = tx.prepare_cached("INSERT INTO owner_refs(ref) VALUES(?)")?;
                for id in &refs {
                    insert.execute([id])?;
                }
            }
        }
        tx.commit()?;
        Ok(refs)
    }
    pub fn attach_text(&mut self, text: &str) -> Result<u64> {
        ensure!(
            self.foreground && !text.is_empty(),
            "Adding an attachment requires an active workspace and non-empty text"
        );
        self.db
            .execute("INSERT INTO attachments(content) VALUES (?)", [text])?;
        Ok(self.db.last_insert_rowid() as u64)
    }
    pub fn attachment(&self, id: u64) -> Result<String> {
        Ok(self
            .db
            .query_row("SELECT content FROM attachments WHERE id=?", [id], |r| {
                r.get(0)
            })?)
    }
    pub fn attachment_texts(&self, body: &Body) -> Result<Vec<String>> {
        body.attachments
            .iter()
            .map(|&id| {
                self.attachment(id)
                    .with_context(|| format!("Could not read text attachment #{id}"))
            })
            .collect()
    }
    /// DL.Runtime.Adapter.InstallCall: validate on the private prefix, then
    /// make the one-shot device handoff available only after commit.
    pub(crate) fn issue_terminal(
        &mut self,
        g: u64,
        src: Turn,
        call: Call,
        selection: &crate::native_terminal::Selection,
    ) -> Result<IssuedTerminal> {
        ensure!(
            call.resource == crate::terminal::RESOURCE,
            "Not a terminal call"
        );
        ensure!(
            serde_json::to_string(&selection.invocation)? == call.action,
            "Terminal selection does not match the registered arguments"
        );
        self.commit_batch_with(
            g,
            vec![
                Event::Propose(call.clone(), src),
                Event::RegisterCall(call.clone()),
                Event::Issue(call.clone()),
            ],
            |tx| crate::native_terminal::bind(tx, &call, g, src, selection),
        )?;
        Ok(IssuedTerminal {
            owner: crate::terminal::Owner {
                generation: g,
                core: call.request.core,
                actor: src.actor,
            },
            call,
        })
    }

    pub(crate) fn issue_reviewed_terminal(
        &mut self,
        g: u64,
        src: Turn,
        review_id: u64,
        call: Call,
        selection: &crate::native_terminal::Selection,
    ) -> Result<Option<IssuedTerminal>> {
        ensure!(
            call.resource == crate::terminal::RESOURCE,
            "Not a terminal call"
        );
        ensure!(
            serde_json::to_string(&selection.invocation)? == call.action,
            "Terminal selection does not match the registered arguments"
        );
        let still_approved: bool = self.db.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM command_reviews
                 WHERE core = ?1 AND id = ?2 AND phase = 'approved'
             )",
            params![call.request.core, review_id],
            |r| r.get(0),
        )?;
        if !still_approved {
            return Ok(None);
        }
        self.commit_batch_with(
            g,
            vec![
                Event::Propose(call.clone(), src),
                Event::RegisterCall(call.clone()),
                Event::Issue(call.clone()),
            ],
            |tx| {
                ensure!(
                    command_review::consume_approved(tx, call.request.core, review_id)?,
                    "Approved command review is no longer available"
                );
                crate::native_terminal::bind(tx, &call, g, src, selection)
            },
        )?;
        Ok(Some(IssuedTerminal {
            owner: crate::terminal::Owner {
                generation: g,
                core: call.request.core,
                actor: src.actor,
            },
            call,
        }))
    }

    pub(crate) fn issue_browser(
        &mut self,
        g: u64,
        src: Turn,
        call: Call,
        selection: &crate::native_browser::Selection,
    ) -> Result<Call> {
        ensure!(
            call.resource == crate::native_browser::RESOURCE,
            "Not a browser call"
        );
        ensure!(
            serde_json::to_string(&selection.invocation)? == call.action,
            "Browser selection does not match the registered arguments"
        );
        self.commit_batch_with(
            g,
            vec![
                Event::Propose(call.clone(), src),
                Event::RegisterCall(call.clone()),
                Event::Issue(call.clone()),
            ],
            |tx| crate::native_browser::bind(tx, &call, g, src, selection),
        )?;
        Ok(call)
    }

    /// DL.Runtime.Adapter.CoreResult: a conversation answer and its completion
    /// become visible together. A failed commit does not publish either fact.
    fn core_result_events(&self, src: Turn, r: &Request, outcome: &Outcome) -> Result<Vec<Event>> {
        ensure!(r.children.is_empty(), "Not a conversation task");
        let job = self
            .kernel
            .jobs
            .get(r)
            .context("Missing conversation task")?;
        let mut events = Vec::with_capacity(2);
        if let Outcome::Success(body) = outcome
            && !job.answers.contains(body)
        {
            events.push(Event::Reply(r.clone(), body.clone(), src));
        }
        events.push(Event::Publish(
            r.clone(),
            Destination::Owner(r.core),
            Notice::Result(outcome.clone()),
            src,
        ));
        Ok(events)
    }

    pub(crate) fn fan_out_events(
        &self,
        r: &Request,
        turn: Turn,
        tasks: &[String],
    ) -> Result<Vec<Event>> {
        let parent = self.kernel.jobs.get(r).context("Missing parent task")?;
        ensure!(
            crate::native_delegate::admitted_goals(tasks),
            "Invalid Worker goals for fan-out"
        );
        if let Some(reason) = self.worker_capacity_error(r.core, tasks.len()) {
            return Err(anyhow::anyhow!(reason));
        }
        let mut key = 0_u64;
        let mut highest = self.kernel.highest;
        let mut events = Vec::new();
        for (index, goal) in tasks.iter().enumerate() {
            if index != 0 {
                key = key.checked_add(1).context("Child key exhausted")?;
            }
            while self.kernel.jobs.contains_key(&r.child(key)) {
                key = key.checked_add(1).context("Child key exhausted")?;
            }
            // DL.AgentWorkerLifecycle.admitDelegation: every delegated goal gets
            // a fresh task-scoped Worker; idle Workers are never reused across tasks.
            highest = highest.checked_add(1).context("Actor ID exhausted")?;
            events.push(Event::Spawn(r.core, highest));
            events.push(Event::Delegate(
                r.clone(),
                r.child(key),
                highest,
                parent.body.for_child(goal.clone()),
                turn,
            ));
        }
        events.push(Event::WaitFor(r.clone(), ROUTER_MAILBOX_WAIT.into(), turn));
        Ok(events)
    }

    fn has_live_child(&self, r: &Request) -> bool {
        self.kernel
            .jobs
            .range(r.child(0)..)
            .take_while(|(id, _)| {
                id.core == r.core && id.key == r.key && id.children.starts_with(&r.children)
            })
            .any(|(id, j)| id.children.len() == r.children.len() + 1 && j.phase.live())
    }

    /// Editing.Stage: stop, switch history, and enqueue without publishing a partial edit.
    pub(crate) fn redo_message(
        &mut self,
        g: u64,
        core: Actor,
        cut: u64,
        ordinal: usize,
        text: String,
    ) -> Result<Request> {
        let old = Request::root(core, cut);
        let k = &self.kernel;
        ensure!(
            k.editable(&old, ordinal, &text),
            "Message cannot be edited in the current state"
        );
        let body = k.body_at(&old, ordinal).context("Message not found")?;
        let mut replacement = k
            .inputs(&old, &k.jobs[&old])
            .take(ordinal)
            .map(std::borrow::Cow::into_owned)
            .chain(std::iter::once(Body {
                text: text.clone(),
                ..body.clone()
            }));
        let first = replacement.next().context("Missing replacement message")?;
        let mut events = Vec::new();
        for (r, job) in k.jobs.range(old.clone()..Request::root(core, k.length)) {
            if job.phase.live() {
                events.push(Event::CancelIntent(r.clone()));
                events.push(Event::Cancel(r.clone()));
            }
            if let Some(t) = k.owning_turn(r, job) {
                events.push(Event::EndTurn(t));
            }
        }
        let fresh = k
            .length
            .checked_add(events.len() as u64)
            .and_then(|n| n.checked_add(1))
            .context("Message IDs exhausted")?;
        ensure!(
            !k.has_unsettled_cut(core, cut, fresh),
            "Cannot redo while an affected external operation has an unconfirmed result"
        );
        let r = Request::root(core, fresh);
        events.push(Event::RedoFrom(core, cut, ordinal, fresh, text));
        events.push(Event::Accept(core, fresh, first, r.clone()));
        events.extend(replacement.map(|body| Event::Follow(r.clone(), core, body)));
        self.commit_batch(g, events)?;
        Ok(r)
    }

    fn commit_batch(&mut self, g: u64, events: Vec<Event>) -> Result<()> {
        self.commit_batch_with(g, events, |_| Ok(()))
    }

    pub(crate) fn complete_cancel(&mut self, r: &Request) -> Result<()> {
        let owner = self
            .kernel
            .jobs
            .get(r)
            .and_then(|j| self.kernel.owning_turn(r, j));
        let mut events = vec![Event::Cancel(r.clone()), Event::CancelAck(r.clone())];
        events.extend(owner.map(Event::EndTurn));
        self.commit_batch_with(self.generation, events, |tx| {
            if owner.is_some() && r.children.is_empty() {
                let epoch = tx
                    .query_row(
                        "SELECT epoch FROM agent_core_captures WHERE core=?1",
                        [r.core],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(epoch) = epoch {
                    agent_routing::abandon_core_in(tx, r.core, epoch)?;
                }
            }
            Ok(())
        })
    }

    fn commit_batch_with(
        &mut self,
        g: u64,
        events: Vec<Event>,
        settle: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<()> {
        self.commit_fact_batch(g, events, true, settle)
    }

    fn commit_fact_batch(
        &mut self,
        g: u64,
        events: Vec<Event>,
        project: bool,
        settle: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<()> {
        self.commit_staged_facts(g, events, project, |_, _| Ok(()), settle)
    }

    fn commit_staged_facts(
        &mut self,
        g: u64,
        events: Vec<Event>,
        project: bool,
        mut stage: impl FnMut(&Connection, &Event) -> Result<()>,
        settle: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            self.foreground && self.generation == g,
            "Stale execution turn"
        );
        let mut k = self.kernel.clone();
        let tx = self.db.transaction()?;
        for e in &self.volatile {
            tx.execute(
                "INSERT INTO facts(body) VALUES (?)",
                [serde_json::to_string(e)?],
            )?;
        }
        for e in &events {
            stage(&tx, e)?;
            ensure!(
                k.allows(
                    e,
                    &Boundary {
                        db: &tx,
                        k: &k,
                        terminal: self.terminal.as_ref(),
                        browser_available: self.browser_available,
                    }
                ),
                "Batch operation not allowed in the current state"
            );
            // OwnerCommit stages ingress on the same preceding prefix as the
            // Actor guard, including any earlier facts in this transaction.
            crate::agent_routing::stage_owner_ingress(&tx, &k, k.length, e)?;
            if let Event::Cancel(r) = e
                && !r.children.is_empty()
                && let Some(turn) = k.jobs.get(r).and_then(|job| k.owning_turn(r, job))
            {
                crate::threads::release_worker_claim(&tx, r.core, turn.actor)?;
            }
            k.apply(e);
            tx.execute(
                "INSERT INTO facts(body) VALUES (?)",
                [serde_json::to_string(e)?],
            )?;
            if project && e.public() {
                tx.execute("INSERT INTO feed(ref) VALUES (?)", [tx.last_insert_rowid()])?;
            }
        }
        settle(&tx)?;
        tx.commit()?;
        self.volatile.clear();
        self.kernel = k;
        Ok(())
    }
    pub(crate) fn registered_notes<'a>(&'a self, r: &'a Request) -> impl Iterator<Item = &'a Call> {
        let first = Call {
            request: r.clone(),
            serial: 0,
            resource: 0,
            action: String::new(),
        };
        self.kernel
            .registered
            .range(first..)
            .take_while(move |c| &c.request == r)
            .filter(|c| c.resource == 0)
    }

    pub(crate) fn note_offer(&self, g: u64, r: &Request, turn: Turn) -> Result<bool> {
        if !self.foreground
            || self.generation != g
            || !self.kernel.online()
            || !self.kernel.owns(r, turn)
            || !crate::team::live(&self.kernel, r, turn.actor)
            || self.idle_task_source(r)?.is_some()
            || r.children.is_empty()
        {
            return Ok(false);
        }
        Ok(self
            .boundary()
            .note_allowed(self.kernel.policy_rev, r.core, turn.actor))
    }

    pub(crate) fn save_native_note(
        &mut self,
        g: u64,
        r: &Request,
        turn: Turn,
        selection: &crate::native_note::Selection,
    ) -> Result<bool> {
        if !self.note_offer(g, r, turn)?
            || crate::native_note::duplicate(&self.db, r, turn.actor, &selection.correlation)?
        {
            return Ok(false);
        }
        let serial = match self.registered_notes(r).last() {
            Some(last) => last
                .serial
                .checked_add(1)
                .context("Note serial exhausted")?,
            None => 0,
        };
        let c = Call {
            request: r.clone(),
            serial,
            resource: 0,
            action: selection.text.clone(),
        };
        let saved = Outcome::Success("Note saved".to_owned().into());
        let events = vec![
            Event::Propose(c.clone(), turn),
            Event::RegisterCall(c.clone()),
            Event::Issue(c.clone()),
            Event::DeviceReply(c.clone(), saved.clone()),
            Event::Receive(c.clone(), saved.clone()),
        ];
        // No external send: stage the note after Issue, before validating its
        // receipt against this same transaction. Any failure rolls all of it back.
        self.commit_staged_facts(
            g,
            events,
            true,
            |tx, event| {
                if matches!(event, Event::DeviceReply(..)) {
                    crate::native_note::stage(tx, &c, turn.actor, selection, &saved)?;
                }
                Ok(())
            },
            |_| Ok(()),
        )?;
        Ok(true)
    }
    pub(crate) fn record_terminal(
        &mut self,
        g: u64,
        turn: Turn,
        c: &Call,
        outcome: &Outcome,
    ) -> Result<bool> {
        if !self.foreground
            || self.generation != g
            || !self.kernel.online()
            || !self.kernel.owns(&c.request, turn)
            || !crate::team::live(&self.kernel, &c.request, turn.actor)
            || c.resource != crate::terminal::RESOURCE
            || !self.kernel.issued.contains(c)
            || !crate::native_terminal::current(&self.db, c, g, turn)?
        {
            return Ok(false);
        }
        if let Some(old) = self.kernel.confirmed.get(c) {
            return Ok(old == outcome);
        }
        ensure!(
            self.boundary()
                .read_receipt(c)?
                .is_none_or(|old| &old == outcome),
            "Conflicting terminal receipt"
        );
        self.commit_staged_facts(g,vec![Event::DeviceReply(c.clone(),outcome.clone()),Event::Receive(c.clone(),outcome.clone())],true,|tx,event| {
            if matches!(event,Event::DeviceReply(..)) {
                tx.execute("INSERT INTO terminal_receipts VALUES (?,?) ON CONFLICT(invocation) DO NOTHING",
                    params![serde_json::to_string(c)?,serde_json::to_string(outcome)?])?;
            }
            Ok(())
        }, |_| Ok(()))?;
        Ok(true)
    }

    pub(crate) fn record_browser(
        &mut self,
        g: u64,
        turn: Turn,
        c: &Call,
        outcome: &Outcome,
    ) -> Result<bool> {
        if !self.foreground
            || self.generation != g
            || !self.kernel.online()
            || !self.kernel.owns(&c.request, turn)
            || !crate::team::live(&self.kernel, &c.request, turn.actor)
            || c.resource != crate::native_browser::RESOURCE
            || !self.kernel.issued.contains(c)
            || !crate::native_browser::current(&self.db, c, g, turn)?
        {
            return Ok(false);
        }
        if let Some(old) = self.kernel.confirmed.get(c) {
            return Ok(old == outcome);
        }
        ensure!(
            self.boundary()
                .read_receipt(c)?
                .is_none_or(|old| &old == outcome),
            "Conflicting browser receipt"
        );
        self.commit_staged_facts(
            g,
            crate::native_browser::receipt_facts(c, outcome),
            true,
            |tx, event| {
                if matches!(event, Event::DeviceReply(..)) {
                    crate::native_browser::record_receipt(tx, c, g, turn, outcome)?;
                }
                Ok(())
            },
            |_| Ok(()),
        )?;
        Ok(true)
    }

    pub fn reconcile(&mut self) -> Result<()> {
        let g = self.generation;
        for (call, recovery) in
            crate::native_browser::reconcile_unconfirmed(&self.db, &self.kernel)?
        {
            if let crate::native_browser::Recovery::Settled(outcome) = recovery
                && self.current_call_worker(&call)
            {
                self.deliver(g, &call, outcome)?;
            }
        }
        for c in self
            .kernel
            .issued
            .difference(&self.kernel.confirmed.keys().cloned().collect())
            .cloned()
            .collect::<Vec<_>>()
        {
            self.reconcile_call(g, &c)?;
        }
        Ok(())
    }
    /// Read-only at the device boundary. Can run after cancellation or a failed
    /// receipt commit; a missing receipt does not authorize another write.
    pub fn reconcile_call(&mut self, g: u64, c: &Call) -> Result<Option<Outcome>> {
        if let Some(o) = self.kernel.confirmed.get(c) {
            return Ok(Some(o.clone()));
        }
        if !self.current_call_worker(c) || !self.kernel.issued.contains(c) {
            return Ok(None);
        }
        let found = self.boundary().read_receipt(c)?;
        if let Some(o) = &found {
            self.deliver(g, c, o.clone())?;
        }
        Ok(found)
    }
    fn deliver(&mut self, g: u64, c: &Call, o: Outcome) -> Result<()> {
        if self.kernel.confirmed.get(c) == Some(&o) {
            return self.dispatch(g, Event::ReceiptAck(c.clone(), o));
        }
        let receive = Event::Receive(c.clone(), o.clone());
        if !self.kernel.allows(&receive, &self.boundary()) {
            self.dispatch(g, Event::DeviceReply(c.clone(), o))?;
        }
        self.dispatch(g, receive)
    }
}

fn checkpoint_codec() -> impl bincode::Options {
    use bincode::Options;
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .reject_trailing_bytes()
}

fn encode_checkpoint(kernel: &Kernel) -> bincode::Result<Vec<u8>> {
    use bincode::Options;
    checkpoint_codec().serialize(&(kernel, &kernel.edits))
}

fn decode_checkpoint(data: &[u8]) -> bincode::Result<Kernel> {
    use bincode::Options;
    let (mut kernel, edits): (Kernel, EditIndex) = checkpoint_codec().deserialize(data)?;
    kernel.edits = edits;
    Ok(kernel)
}

#[cfg(test)]
mod checkpoint_codec_tests {
    use super::*;

    #[test]
    fn binary_checkpoint_round_trips_omitted_and_present_thread_refs() -> Result<()> {
        // Adapter.CheckpointCodecAssumptions.roundTrip: Serde's JSON field
        // omission must not shift later fields in the positional bincode format.
        let welcome = WelcomeText::default();
        let mut kernel = Kernel::default();
        for event in welcome_facts(welcome.clone())? {
            kernel.apply(&event);
        }
        let sample = Request::root(1, 0);
        let linked = Request::root(1, 1);
        let linked_body = Body {
            text: "See the earlier task".into(),
            thread_refs: vec![crate::ThreadLink::Task(sample.clone())],
            ..Body::default()
        };
        kernel.apply(&Event::Accept(1, 1, linked_body.clone(), linked.clone()));

        let bytes = encode_checkpoint(&kernel)?;
        let decoded = decode_checkpoint(&bytes)?;
        assert_eq!(decoded.jobs[&sample].body, Body::from(welcome.question));
        assert_eq!(decoded.jobs[&sample].answers, [Body::from(welcome.answer)]);
        assert_eq!(decoded.jobs[&linked].body, linked_body);
        assert_eq!(encode_checkpoint(&decoded)?, bytes);
        Ok(())
    }
}

fn read_kernel(db: &Connection) -> Result<(u64, Kernel)> {
    // Adapter.recoveryCursor: v1/v2 are derived caches, not a source of facts.
    // Their positional layout may be shifted even when decoding appears to succeed.
    let snapshot: Option<(u64, Vec<u8>)> = db
        .query_row(
            "SELECT generation,body FROM snapshot_v3 WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let mut recovered = None;
    if let Some((generation, data)) = snapshot
        && let Ok(kernel) = decode_checkpoint(&data)
    {
        let last: u64 = db.query_row("SELECT COALESCE(MAX(id),0) FROM facts", [], |r| r.get(0))?;
        if kernel.length <= last {
            recovered = Some((generation, kernel));
        }
    }
    let (mut generation, mut kernel) = recovered.unwrap_or_default();
    let mut stmt = db.prepare("SELECT id,body FROM facts WHERE id>? ORDER BY id")?;
    for row in stmt.query_map([kernel.length], |r| {
        Ok((r.get::<_, u64>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, body) = row?;
        let event: Event = serde_json::from_str(&body)
            .with_context(|| format!("Failed to decode committed event {id}"))?;
        if matches!(event, Event::Restart) {
            generation += 1;
        }
        kernel.apply(&event);
    }
    // Cancellation history still folds normally before the tombstone overlay.
    let mut stmt = db.prepare("SELECT worker,core FROM retired_workers")?;
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    for row in rows {
        let (worker, core): (Actor, Actor) = row?;
        if kernel.workers.get(&worker) == Some(&core) {
            kernel.workers.remove(&worker);
            kernel.queues.remove(&worker);
        }
    }
    Ok((generation, kernel))
}

fn open_code_session_shape(id: &str) -> bool {
    id.strip_prefix("ses_").is_some_and(|rest| {
        rest.len() == 26 && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

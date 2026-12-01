//! SingleApp.Step + Paging: one local writer, fact and reference share a transaction.
use crate::config::{AppConfig, config_dir};
use crate::fork::{self, ForkPoint, InheritedTurn};
use crate::frontend_settings::{self, FrontendSettings, FrontendSettingsUpdate};
use crate::kernel::*;
use crate::provider_auth::{OAuthBinding, ProviderKind, StoredCredential};
use crate::user_profile::{self, UserProfile, UserProfileUpdate};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// DL.Runtime.Welcome.history, in chronological order for the fact store.
fn welcome_facts() -> [Event; 7] {
    let core = 1;
    let request = Request::root(core, 0);
    let turn = Turn {
        actor: core,
        slot: 0,
        epoch: 3,
    };
    let question = Body::from("How do I turn a discussion into a next step?".to_owned());
    let answer = Body::from("Write down what you agreed on, then pick one thing you can do now.\n\nFor example, after planning a trip, your next step could be: tonight, look up two trains that leave on Saturday and send the times and fares to your travel companions.".to_owned());
    [
        Event::NewSession(core, SessionBinding::Unbound),
        Event::RenameSession(core, "Example session".into()),
        Event::Accept(core, 0, question, request.clone()),
        Event::Tick(core),
        Event::Reply(request.clone(), answer.clone(), turn),
        Event::Publish(
            request,
            Destination::Owner(core),
            Notice::Result(Outcome::Success(answer)),
            turn,
        ),
        Event::EndTurn(turn),
    ]
}

pub struct Store {
    db: Connection,
    config_dir: Option<PathBuf>,
    pub config: AppConfig,
    memory_oauth: BTreeMap<String, OAuthBinding>,
    pub frontend_settings: FrontendSettings,
    pub user_profile: UserProfile,
    pub kernel: Kernel,
    pub generation: u64,
    pub foreground: bool,
    volatile: Vec<Event>,
}
pub struct Boundary<'a> {
    db: &'a Connection,
    k: &'a Kernel,
}
impl Resources for Boundary<'_> {
    fn available(&self, c: &Call) -> bool {
        c.resource == 0
    }
    fn authorized(&self, rev: u64, c: &Call) -> bool {
        rev % 2 == 1 && c.resource == 0
    }
    fn receipt(&self, c: &Call, o: &Outcome) -> bool {
        self.read_receipt(c).ok().flatten().as_ref() == Some(o)
    }
    fn satisfied(&self, r: &Request, _: Turn, why: &str) -> bool {
        match why {
            "child" => {
                let mut children = self
                    .k
                    .jobs
                    .iter()
                    .filter(|(id, _)| id.parent().as_ref() == Some(r))
                    .peekable();
                children.peek().is_some() && children.all(|(_, j)| !j.phase.live())
            }
            "device" => self.k.confirmed.keys().any(|c| &c.request == r),
            _ => false,
        }
    }
}
impl Boundary<'_> {
    fn read_receipt(&self, c: &Call) -> Result<Option<Outcome>> {
        let text: Option<String> = self
            .db
            .query_row(
                "SELECT receipt FROM notes WHERE invocation=?1",
                [serde_json::to_string(c)?],
                |row| row.get(0),
            )
            .optional()?;
        Ok(text.map(|v| serde_json::from_str(&v)).transpose()?)
    }
}
impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let dir = config_dir(path);
        let config = AppConfig::load(&dir)?;
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;",
        )?;
        Self::init(db, config, Some(dir))
    }

    pub fn memory() -> Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA journal_mode=MEMORY;")?;
        Self::init(db, AppConfig::default(), None)
    }

    fn init(mut db: Connection, config: AppConfig, config_dir: Option<PathBuf>) -> Result<Self> {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
        let initialized: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='facts')",
            [],
            |row| row.get(0),
        )?;
        tx.execute_batch("
            CREATE TABLE IF NOT EXISTS facts(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS feed(pos INTEGER PRIMARY KEY, ref INTEGER NOT NULL UNIQUE REFERENCES facts(id));
            CREATE TABLE IF NOT EXISTS notes(invocation TEXT PRIMARY KEY, content TEXT NOT NULL, receipt TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS attachments(id INTEGER PRIMARY KEY, content TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS owner_refs(pos INTEGER PRIMARY KEY, ref INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS opencode_sessions(core INTEGER PRIMARY KEY, id TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS inherited_turns(
                core INTEGER NOT NULL, turn_key INTEGER NOT NULL, body TEXT NOT NULL,
                PRIMARY KEY(core, turn_key)
            ) WITHOUT ROWID;
            CREATE TABLE IF NOT EXISTS snapshot_v1(singleton INTEGER PRIMARY KEY CHECK(singleton=1), generation INTEGER NOT NULL, body BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS snapshot_v2(singleton INTEGER PRIMARY KEY CHECK(singleton=1), generation INTEGER NOT NULL, body BLOB NOT NULL);")?;
        tx.execute_batch(frontend_settings::SCHEMA)?;
        let frontend_settings = frontend_settings::load(&tx, config_dir.as_deref())?;
        user_profile::init(&tx)?;
        let user_profile = user_profile::load(&tx, config_dir.is_some())?;
        if !initialized {
            for event in welcome_facts() {
                tx.execute(
                    "INSERT INTO facts(body) VALUES (?)",
                    [serde_json::to_string(&event)?],
                )?;
                if event.public() {
                    tx.execute("INSERT INTO feed(ref) VALUES (?)", [tx.last_insert_rowid()])?;
                }
            }
        }
        tx.commit()?;
        let snapshot = db
            .query_row(
                "SELECT generation,body FROM snapshot_v2 WHERE singleton=1",
                [],
                |r| Ok((r.get::<_, u64>(0)?, r.get::<_, Vec<u8>>(1)?)),
            )
            .optional()?;
        let (mut generation, mut kernel) = match snapshot {
            Some((g, data)) => {
                let (mut kernel, edits): (Kernel, EditIndex) = bincode::deserialize(&data)?;
                kernel.edits = edits;
                (g, kernel)
            }
            None => match db
                .query_row(
                    "SELECT generation,body FROM snapshot_v1 WHERE singleton=1",
                    [],
                    |r| Ok((r.get::<_, u64>(0)?, r.get::<_, Vec<u8>>(1)?)),
                )
                .optional()?
            {
                Some((g, data)) => (g, bincode::deserialize::<Kernel>(&data)?),
                None => (0, Kernel::default()),
            },
        };
        {
            let mut stmt = db.prepare("SELECT body FROM facts WHERE id>? ORDER BY id")?;
            for row in stmt.query_map([kernel.length], |r| r.get::<_, String>(0))? {
                let e: Event =
                    serde_json::from_str(&row?).context("Failed to decode committed event")?;
                if matches!(e, Event::Restart) {
                    generation += 1;
                }
                kernel.apply(&e);
            }
        }
        Ok(Self {
            db,
            config_dir,
            config,
            memory_oauth: BTreeMap::new(),
            frontend_settings,
            user_profile,
            kernel,
            generation,
            foreground: false,
            volatile: Vec::new(),
        })
    }
    pub fn boundary(&self) -> Boundary<'_> {
        Boundary {
            db: &self.db,
            k: &self.kernel,
        }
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
            self.append(Event::Restart)?;
            self.generation += 1;
            self.foreground = true;
        }
        Ok(())
    }
    pub fn suspend(&mut self) {
        self.foreground = false;
    }
    pub fn checkpoint(&self) -> Result<()> {
        if self.volatile.is_empty() {
            self.db.execute(
                "INSERT OR REPLACE INTO snapshot_v2 VALUES(1,?,?)",
                params![
                    self.generation,
                    bincode::serialize(&(&self.kernel, &self.kernel.edits))?
                ],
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

    /// `Fork.inheritedContext`: do not read or decode turns beyond the unused context slots.
    pub(crate) fn inherited_context(
        &self,
        core: Actor,
        limit: usize,
    ) -> Result<Vec<InheritedTurn>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.read_inherited(
            "SELECT body FROM inherited_turns WHERE core=?1 ORDER BY turn_key DESC LIMIT ?2",
            core,
            limit as u64,
        )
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
        let inherited = self.inherited_through(source, point.key())?;
        let turns = fork::through(&self.kernel, source, inherited, point)
            .context("Fork message is no longer visible")?;
        self.append_with_history(event, Some((fresh, &turns)))?;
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
    /// Install a delegated batch and the parent's wait together. No partial fan-out on restart.
    pub fn dispatch_batch(&mut self, g: u64, events: Vec<Event>) -> Result<()> {
        ensure!(
            events.iter().all(|e| matches!(
                e,
                Event::Spawn(..) | Event::Delegate(..) | Event::WaitFor(..)
            )),
            "Invalid delegation"
        );
        self.commit_batch(g, events)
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
        ensure!(
            self.foreground && self.generation == g,
            "Stale execution turn"
        );
        let mut k = self.kernel.clone();
        for e in &events {
            ensure!(
                k.allows(
                    e,
                    &Boundary {
                        db: &self.db,
                        k: &k
                    }
                ),
                "Batch operation not allowed in the current state"
            );
            k.apply(e);
        }
        let tx = self.db.transaction()?;
        for e in self.volatile.iter().chain(&events) {
            tx.execute(
                "INSERT INTO facts(body) VALUES (?)",
                [serde_json::to_string(e)?],
            )?;
            if e.public() {
                tx.execute("INSERT INTO feed(ref) VALUES (?)", [tx.last_insert_rowid()])?;
            }
        }
        tx.commit()?;
        self.volatile.clear();
        self.kernel = k;
        Ok(())
    }
    pub fn record_note(&mut self, g: u64, c: &Call) -> Result<()> {
        self.dispatch(g, Event::RegisterCall(c.clone()))?;
        self.dispatch(g, Event::Issue(c.clone()))?;
        // Device boundary: one durable note and its authentic receipt. Never entered by recovery.
        let o = Outcome::Success("Note saved".to_string().into());
        self.db.execute(
            "INSERT INTO notes(invocation,content,receipt) VALUES (?,?,?)",
            params![
                serde_json::to_string(c)?,
                c.action,
                serde_json::to_string(&o)?
            ],
        )?;
        self.deliver(g, c, o)
    }
    pub fn reconcile(&mut self) -> Result<()> {
        let g = self.generation;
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
        if !self.kernel.issued.contains(c) {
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

fn open_code_session_shape(id: &str) -> bool {
    id.strip_prefix("ses_").is_some_and(|rest| {
        rest.len() == 26 && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

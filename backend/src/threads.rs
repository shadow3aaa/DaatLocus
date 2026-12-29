//! Indexed SQLite translation of DL.Thread. Principals at this boundary are
//! supplied by the trusted local caller, not by serialized model output.
use crate::kernel::{Actor, Kernel, Phase, Request, SessionStatus};
use crate::time_port::{Duration, Instant};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

pub(crate) const CHANNEL_DOMAIN: &str = "actor_channel";

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS threads(
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        core INTEGER NOT NULL,
        domain TEXT NOT NULL,
        topic_key TEXT NOT NULL,
        UNIQUE(core, domain, topic_key),
        UNIQUE(core, id)
    );
    CREATE TABLE IF NOT EXISTS thread_messages(
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        core INTEGER NOT NULL,
        thread INTEGER NOT NULL,
        author_kind INTEGER NOT NULL CHECK(author_kind IN (0,1)),
        author INTEGER NOT NULL,
        source_key TEXT NOT NULL,
        text TEXT NOT NULL,
        links TEXT NOT NULL,
        UNIQUE(core, id),
        UNIQUE(core, thread, author_kind, author, source_key)
    );
    CREATE INDEX IF NOT EXISTS thread_history ON thread_messages(core, thread, id);
    CREATE TABLE IF NOT EXISTS thread_subscriptions(
        core INTEGER NOT NULL,
        thread INTEGER NOT NULL,
        worker INTEGER NOT NULL,
        PRIMARY KEY(core, thread, worker)
    ) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS thread_inbox(
        core INTEGER NOT NULL,
        thread INTEGER NOT NULL,
        worker INTEGER NOT NULL,
        message INTEGER NOT NULL,
        PRIMARY KEY(core, thread, worker, message)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS thread_inbox_worker_seek ON thread_inbox(core,worker,message,thread);
    CREATE INDEX IF NOT EXISTS thread_subscription_worker ON thread_subscriptions(core,worker,thread);
    CREATE TABLE IF NOT EXISTS thread_worker_claims(
        nonce INTEGER PRIMARY KEY AUTOINCREMENT,
        core INTEGER NOT NULL, worker INTEGER NOT NULL, thread INTEGER NOT NULL,
        message INTEGER NOT NULL, generation INTEGER NOT NULL, UNIQUE(core,worker)
    );
    CREATE TABLE IF NOT EXISTS thread_worker_receipts(
        core INTEGER NOT NULL, worker INTEGER NOT NULL, thread INTEGER NOT NULL,
         message INTEGER NOT NULL, body TEXT NOT NULL, request TEXT,
        PRIMARY KEY(core,worker,thread,message)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS thread_claims_by_channel ON thread_worker_claims(core,thread);
    CREATE INDEX IF NOT EXISTS thread_receipts_by_channel ON thread_worker_receipts(core,thread);";

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    let has_request = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('thread_worker_receipts') WHERE name='request')",
        [], |r| r.get::<_, bool>(0),
    )?;
    if !has_request {
        db.execute_batch("ALTER TABLE thread_worker_receipts ADD COLUMN request TEXT;")?;
    }
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS thread_worker_context ON
        thread_worker_receipts(core,worker,request,message DESC) WHERE request IS NOT NULL;",
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadMessageId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadPrincipal {
    Router,
    Worker(Actor),
}

impl ThreadPrincipal {
    fn fields(self) -> (i64, i64) {
        match self {
            Self::Router => (0, 0),
            Self::Worker(w) => (1, actor_key(w)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadTopic {
    pub domain: String,
    pub key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadLink {
    Thread(ThreadId),
    Message(ThreadMessageId),
    Worker(Actor),
    Task(Request),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMessage {
    pub id: ThreadMessageId,
    pub thread: ThreadId,
    pub author: ThreadPrincipal,
    pub source_key: String,
    pub text: String,
    pub links: Vec<ThreadLink>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkerInboxResult {
    Ignored,
    Contribution { summary: String },
    InTask,
}

impl WorkerInboxResult {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Ignored => true,
            Self::Contribution { summary } => fits(summary, 16_384),
            Self::InTask => false, // Only the writer can record this receipt.
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct InboxTicket {
    pub core: Actor,
    pub worker: Actor,
    pub generation: u64,
    pub expires: Instant,
    thread: ThreadId,
    message: ThreadMessageId,
    ids: [u64; WORKER_PAGE_LIMIT],
    count: usize,
    nonce: i64,
}

const WORKER_PAGE_LIMIT: usize = 32; // DL.AgentMailbox.Batch.limit

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ThreadObject {
    Thread {
        id: ThreadId,
        topic: ThreadTopic,
    },
    Message(ThreadMessage),
    Worker(Actor),
    Task {
        request: Request,
        actor: Actor,
        phase: Phase,
    },
}

/// A session-scoped port for the trusted backend host. The borrow keeps the
/// actor directory and the database writer under one backend boundary.
pub struct Threads<'a> {
    db: &'a mut Connection,
    kernel: &'a Kernel,
    foreground: bool,
    core: Actor,
}

impl<'a> Threads<'a> {
    pub(crate) fn new(
        db: &'a mut Connection,
        kernel: &'a Kernel,
        foreground: bool,
        core: Actor,
    ) -> Self {
        Self {
            db,
            kernel,
            foreground,
            core,
        }
    }

    fn access(&self) -> Access<'a> {
        Access {
            kernel: self.kernel,
            core: self.core,
        }
    }

    fn ensure_writable(&self) -> Result<()> {
        ensure!(
            self.foreground
                && self
                    .kernel
                    .session_records
                    .get(&self.core)
                    .is_some_and(|s| s.status == SessionStatus::Active),
            "Thread session is not active"
        );
        Ok(())
    }

    /// Resolve a topic only in the captured session's namespace.
    pub fn find(&self, topic: &ThreadTopic) -> Result<Option<ThreadId>> {
        if !self.access().session() {
            return Ok(None);
        }
        find_topic(self.db, self.core, topic)
    }

    /// Open idempotently; the same topic in another session is independent.
    pub fn open(&mut self, topic: &ThreadTopic) -> Result<ThreadId> {
        self.ensure_writable()?;
        ensure!(
            topic.domain != CHANNEL_DOMAIN,
            "Actor channels must be created with a subscriber"
        );
        let tx = self.db.transaction()?;
        let id = open_topic(&tx, self.core, topic)?;
        tx.commit()?;
        Ok(id)
    }

    /// Trusted coordinator operation. Turning off delivery clears this inbox,
    /// not history; turning it on does not replay past messages.
    pub fn subscribe(&mut self, id: ThreadId, worker: Actor, on: bool) -> Result<()> {
        self.ensure_writable()?;
        let access = self.access();
        let tx = self.db.transaction()?;
        let thread = thread_key(id)?;
        ensure!(
            access.belongs(worker) && has_thread(&tx, access.core, thread)?,
            "Thread subscription is unavailable"
        );
        change_member(&tx, access.core, id, worker, on)?;
        tx.commit()?;
        Ok(())
    }

    /// Commit the immutable message and all live deliveries together.
    pub fn append(
        &mut self,
        id: ThreadId,
        author: ThreadPrincipal,
        source_key: &str,
        text: &str,
        links: &[ThreadLink],
    ) -> Result<ThreadMessageId> {
        self.ensure_writable()?;
        let access = self.access();
        let tx = self.db.transaction()?;
        let message = append_in(&tx, access, id, author, source_key, text, links)?;
        tx.commit()?;
        Ok(message)
    }
}

pub(crate) fn append_in(
    tx: &Connection,
    access: Access<'_>,
    id: ThreadId,
    author: ThreadPrincipal,
    source_key: &str,
    text: &str,
    links: &[ThreadLink],
) -> Result<ThreadMessageId> {
    let thread = thread_key(id)?;
    ensure!(
        access.may_read(tx, thread, author)?,
        "Thread is unavailable"
    );
    ensure!(
        fits(source_key, 256) && fits(text, 65_536) && links.len() <= 32,
        "Invalid thread message"
    );
    let core = actor_key(access.core);
    let (kind, actor) = author.fields();
    let prior = tx
        .query_row(
            "SELECT id,text,links FROM thread_messages
            WHERE core=?1 AND thread=?2 AND author_kind=?3 AND author=?4 AND source_key=?5",
            params![core, thread, kind, actor, source_key],
            |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    if let Some((id, old_text, old_links)) = prior {
        ensure!(
            old_text == text && serde_json::from_str::<Vec<ThreadLink>>(&old_links)? == links,
            "Thread source key has different content"
        );
        return Ok(ThreadMessageId(id));
    }
    for link in links {
        ensure!(
            access.resolves(tx, author, link)?,
            "Invalid thread reference"
        );
    }
    tx.execute(
        "INSERT INTO thread_messages(core,thread,author_kind,author,source_key,text,links)
            VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            core,
            thread,
            kind,
            actor,
            source_key,
            text,
            serde_json::to_string(links)?
        ],
    )
    .map_err(id_error)?;
    let message = tx.last_insert_rowid();
    let channel = is_channel(tx, access.core, id)?;
    let mut query =
        tx.prepare("SELECT worker FROM thread_subscriptions WHERE core=?1 AND thread=?2")?;
    let workers = query.query_map(params![core, thread], |r| r.get::<_, i64>(0))?;
    let mut insert =
        tx.prepare("INSERT INTO thread_inbox(core,thread,worker,message) VALUES (?1,?2,?3,?4)")?;
    for worker in workers {
        let worker = worker?;
        if access.belongs(worker as Actor)
            && (!channel || author != ThreadPrincipal::Worker(worker as Actor))
        {
            insert.execute(params![core, thread, worker, message])?;
        }
    }
    Ok(ThreadMessageId(message as u64))
}

impl Threads<'_> {
    /// One-hop lookup; no implicit recursive expansion.
    pub fn resolve(&self, who: ThreadPrincipal, link: &ThreadLink) -> Result<Option<ThreadObject>> {
        resolve_in(self.db, self.access(), who, link)
    }
}

pub(crate) fn resolve_in(
    db: &Connection,
    access: Access<'_>,
    who: ThreadPrincipal,
    link: &ThreadLink,
) -> Result<Option<ThreadObject>> {
    let core = actor_key(access.core);
    Ok(match link {
        ThreadLink::Thread(id) => {
            let Some(key) = to_key(id.0) else {
                return Ok(None);
            };
            if !access.reads_scope(db, key, who)? {
                return Ok(None);
            }
            db.query_row(
                "SELECT domain,topic_key FROM threads WHERE core=?1 AND id=?2",
                params![core, key],
                |r| {
                    Ok(ThreadObject::Thread {
                        id: *id,
                        topic: ThreadTopic {
                            domain: r.get(0)?,
                            key: r.get(1)?,
                        },
                    })
                },
            )
            .optional()?
        }
        ThreadLink::Message(id) => {
            let Some(key) = to_key(id.0) else {
                return Ok(None);
            };
            if !access.session() {
                return Ok(None);
            }
            let row = db
                .query_row(
                    "SELECT id,thread,author_kind,author,source_key,text,links
                    FROM thread_messages WHERE core=?1 AND id=?2",
                    params![core, key],
                    message_row,
                )
                .optional()?;
            match row {
                Some(row) if access.may_read(db, row.thread as i64, who)? => {
                    Some(ThreadObject::Message(row.decode()?))
                }
                _ => None,
            }
        }
        ThreadLink::Worker(w) if access.worker_visible(who, *w) => Some(ThreadObject::Worker(*w)),
        ThreadLink::Task(r) => access.task_actor(who, r).map(|actor| ThreadObject::Task {
            request: r.clone(),
            actor,
            phase: access.kernel.jobs[r].phase.clone(),
        }),
        _ => None,
    })
}

impl Threads<'_> {
    /// Ascending page of immutable history after the given message ID.
    pub fn history(
        &self,
        id: ThreadId,
        who: ThreadPrincipal,
        after: ThreadMessageId,
        limit: u32,
    ) -> Result<Vec<ThreadMessage>> {
        let thread = thread_key(id)?;
        let access = self.access();
        ensure!(
            access.may_read(self.db, thread, who)?,
            "Thread is unavailable"
        );
        history_page(
            self.db,
            access.core,
            id,
            after.0,
            i64::MAX as u64,
            page_limit(limit),
        )
    }

    /// Ascending page of this Worker's pending deliveries; a read does not consume.
    pub fn inbox(&self, id: ThreadId, worker: Actor, limit: u32) -> Result<Vec<ThreadMessage>> {
        let thread = thread_key(id)?;
        let access = self.access();
        ensure!(
            access.may_read(self.db, thread, ThreadPrincipal::Worker(worker))?,
            "Thread inbox is unavailable"
        );
        let mut query = self.db.prepare(
            "SELECT m.id,m.thread,m.author_kind,m.author,m.source_key,m.text,m.links
            FROM thread_inbox AS i CROSS JOIN thread_messages AS m
            ON m.core=i.core AND m.id=i.message
            WHERE i.core=?1 AND i.thread=?2 AND i.worker=?3 ORDER BY i.message LIMIT ?4",
        )?;
        let rows = query.query_map(
            params![
                actor_key(access.core),
                thread,
                actor_key(worker),
                page_limit(limit)
            ],
            message_row,
        )?;
        rows.map(|row| row?.decode()).collect()
    }

    /// A completed automatic delivery, scoped like this Worker's inbox.
    pub fn worker_receipt(
        &self,
        id: ThreadId,
        worker: Actor,
        message: ThreadMessageId,
    ) -> Result<Option<WorkerInboxResult>> {
        let thread = thread_key(id)?;
        let Some(message) = to_key(message.0) else {
            return Ok(None);
        };
        let access = self.access();
        ensure!(
            access.may_read(self.db, thread, ThreadPrincipal::Worker(worker))?,
            "Thread inbox is unavailable"
        );
        self.db.query_row("SELECT body FROM thread_worker_receipts WHERE core=?1 AND worker=?2 AND thread=?3 AND message=?4",
            params![actor_key(self.core),actor_key(worker),thread,message], |r| r.get::<_, String>(0))
            .optional()?.map(|body| Ok(serde_json::from_str(&body)?)).transpose()
    }

    /// Consume exactly the first pending item, never a later item's ID.
    pub fn acknowledge(
        &mut self,
        id: ThreadId,
        worker: Actor,
        message: ThreadMessageId,
    ) -> Result<()> {
        self.ensure_writable()?;
        let access = self.access();
        let tx = self.db.transaction()?;
        let thread = thread_key(id)?;
        ensure!(
            access.may_read(&tx, thread, ThreadPrincipal::Worker(worker))?,
            "Thread inbox is unavailable"
        );
        let core = actor_key(access.core);
        let worker = actor_key(worker);
        let head = tx
            .query_row(
                "SELECT message FROM thread_inbox
            WHERE core=?1 AND thread=?2 AND worker=?3 ORDER BY message LIMIT 1",
                params![core, thread, worker],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        let head = head
            .filter(|id| Some(*id) == to_key(message.0))
            .context("Message is not at the head of the thread inbox")?;
        tx.execute(
            "DELETE FROM thread_inbox WHERE core=?1 AND thread=?2 AND worker=?3 AND message=?4",
            params![core, thread, worker, head],
        )?;
        tx.commit()?;
        Ok(())
    }
}

/// Ascending scoped prefix; appends past its cutoff cannot join this claim.
fn worker_page(
    db: &Connection,
    core: Actor,
    worker: Actor,
    through: u64,
) -> Result<Vec<StoredMessage>> {
    let mut q = db.prepare_cached("SELECT m.id,m.thread,m.author_kind,m.author,m.source_key,m.text,m.links
        FROM thread_inbox i INDEXED BY thread_inbox_worker_seek
        CROSS JOIN thread_subscriptions s ON s.core=i.core AND s.thread=i.thread AND s.worker=i.worker
        CROSS JOIN threads t ON t.core=i.core AND t.id=i.thread
        CROSS JOIN thread_messages m ON m.core=i.core AND m.thread=i.thread AND m.id=i.message
        WHERE i.core=?1 AND i.worker=?2 AND i.message<=?3 ORDER BY i.message LIMIT ?4")?;
    Ok(q.query_map(
        params![
            actor_key(core),
            actor_key(worker),
            through,
            WORKER_PAGE_LIMIT
        ],
        message_row,
    )?
    .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn has_worker_delivery(db: &Connection, core: Actor, worker: Actor) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM thread_inbox INDEXED BY thread_inbox_worker_seek
        WHERE core=?1 AND worker=?2)",
        )?
        .query_row(params![actor_key(core), actor_key(worker)], |r| r.get(0))?)
}

pub(crate) fn worker_claimed(db: &Connection, core: Actor, worker: Actor) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM thread_worker_claims WHERE core=?1 AND worker=?2)",
        )?
        .query_row(params![actor_key(core), actor_key(worker)], |r| r.get(0))?)
}

pub(crate) fn claim_worker(
    db: &mut Connection,
    core: Actor,
    worker: Actor,
    generation: u64,
) -> Result<Option<(InboxTicket, Vec<ThreadMessage>)>> {
    let now = Instant::now();
    let tx = db.transaction()?;
    if worker_claimed(&tx, core, worker)? {
        return Ok(None);
    }
    let rows = worker_page(&tx, core, worker, i64::MAX as u64)?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    tx.execute("INSERT INTO thread_worker_claims(core,worker,thread,message,generation) VALUES (?1,?2,?3,?4,?5)",
        params![actor_key(core),actor_key(worker),first.thread,first.id,generation]).map_err(id_error)?;
    let mut ids = [0; WORKER_PAGE_LIMIT];
    for (id, row) in ids.iter_mut().zip(&rows) {
        *id = row.id;
    }
    let ticket = InboxTicket {
        core,
        worker,
        generation,
        expires: now + Duration::from_secs(25),
        thread: ThreadId(first.thread),
        message: ThreadMessageId(first.id),
        ids,
        count: rows.len(),
        nonce: tx.last_insert_rowid(),
    };
    let messages = rows
        .into_iter()
        .map(StoredMessage::decode)
        .collect::<Result<_>>()?;
    tx.commit()?;
    Ok(Some((ticket, messages)))
}

pub(crate) enum InboxCompletion<'a> {
    Detached(Option<&'a WorkerInboxResult>),
    Task(Option<&'a Request>),
}

/// Bounded recent receipts from this exact Worker task. Recheck membership;
/// cached context must not retain unreadable channel content on a later turn.
pub(crate) fn worker_task_context(
    db: &Connection,
    r: &Request,
    worker: Actor,
) -> Result<Vec<ThreadMessage>> {
    let mut q = db.prepare_cached(
        "WITH recent AS MATERIALIZED (
            SELECT thread,message FROM thread_worker_receipts INDEXED BY thread_worker_context
            WHERE core=?1 AND worker=?2 AND request=?3 AND request IS NOT NULL
            ORDER BY message DESC LIMIT ?4
        )
        SELECT m.id,m.thread,m.author_kind,m.author,m.source_key,m.text,m.links FROM recent z
        CROSS JOIN thread_subscriptions s ON s.core=?1 AND s.thread=z.thread AND s.worker=?2
        CROSS JOIN threads t ON t.core=s.core AND t.id=s.thread
        CROSS JOIN thread_messages m ON m.core=s.core AND m.thread=z.thread AND m.id=z.message
        ORDER BY m.id",
    )?;
    q.query_map(
        params![
            actor_key(r.core),
            actor_key(worker),
            serde_json::to_string(r)?,
            WORKER_PAGE_LIMIT
        ],
        message_row,
    )?
    .map(|row| row?.decode())
    .collect()
}

/// This is both an acknowledgement and a durable result or neither. If no
/// admissible result exists, release the exact reservation without consuming.
pub(crate) fn finish_worker(
    db: &mut Connection,
    ticket: InboxTicket,
    eligible: bool,
    completion: InboxCompletion<'_>,
    kernel: &Kernel,
) -> Result<bool> {
    let tx = db.transaction()?;
    let core = actor_key(ticket.core);
    let worker = actor_key(ticket.worker);
    let exact: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM thread_worker_claims
        WHERE nonce=?1 AND core=?2 AND worker=?3 AND thread=?4 AND message=?5 AND generation=?6)",
        params![
            ticket.nonce,
            core,
            worker,
            ticket.thread.0,
            ticket.message.0,
            ticket.generation
        ],
        |r| r.get(0),
    )?;
    if !exact {
        return Ok(false);
    }
    let mut acknowledged = false;
    let receipt = match completion {
        InboxCompletion::Detached(value) if Instant::now() < ticket.expires => {
            value.filter(|v| v.valid()).map(|v| (v, None))
        }
        InboxCompletion::Task(Some(r)) => {
            Some((&WorkerInboxResult::InTask, Some(serde_json::to_string(r)?)))
        }
        _ => None,
    };
    if let Some((value, request)) = receipt.filter(|_| eligible) {
        let ids = &ticket.ids[..ticket.count];
        let rows = worker_page(&tx, ticket.core, ticket.worker, ids[ids.len() - 1])?;
        if rows.iter().map(|row| row.id).eq(ids.iter().copied()) {
            let receipt = serde_json::to_string(value)?;
            let mut may_relay = true;
            for row in rows {
                if matches!(value, WorkerInboxResult::Contribution { .. }) {
                    may_relay &= !is_channel(&tx, ticket.core, ThreadId(row.thread))?;
                }
                tx.execute("INSERT INTO thread_worker_receipts(core,worker,thread,message,body,request) VALUES (?1,?2,?3,?4,?5,?6)",
                    params![core,worker,row.thread,row.id,receipt,request])?;
                ensure!(tx.execute("DELETE FROM thread_inbox WHERE core=?1 AND worker=?2 AND thread=?3 AND message=?4",
                    params![core,worker,row.thread,row.id])? == 1, "Thread delivery is not pending");
            }
            if let WorkerInboxResult::Contribution { summary } = value
                && may_relay
            {
                crate::agent_routing::stage_worker_message(
                    &tx,
                    Access {
                        kernel,
                        core: ticket.core,
                    },
                    ticket.worker,
                    None,
                    format!("inbox/{}", ticket.message.0),
                    None,
                    summary.clone(),
                )?;
            }
            acknowledged = true;
        }
    }
    tx.execute(
        "DELETE FROM thread_worker_claims WHERE nonce=?1",
        [ticket.nonce],
    )?;
    tx.commit()?;
    Ok(acknowledged)
}

pub(crate) fn recover_worker_claims(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM thread_worker_claims", [])?;
    Ok(())
}

/// A task owns the slot until its cancellation commits. The old callback's
/// nonce cannot match a new claim even if the same Worker is used again.
pub(crate) fn release_worker_claim(db: &Connection, core: Actor, worker: Actor) -> Result<()> {
    db.execute(
        "DELETE FROM thread_worker_claims WHERE core=?1 AND worker=?2",
        params![actor_key(core), actor_key(worker)],
    )?;
    Ok(())
}

pub(crate) fn remove_worker(db: &Connection, core: Actor, worker: Actor) -> Result<()> {
    let channels = db
        .prepare_cached(
            "SELECT s.thread FROM thread_subscriptions s INDEXED BY thread_subscription_worker
         CROSS JOIN threads t ON t.core=s.core AND t.id=s.thread
         WHERE s.core=?1 AND s.worker=?2 AND t.domain=?3",
        )?
        .query_map(
            params![actor_key(core), actor_key(worker), CHANNEL_DOMAIN],
            |r| r.get::<_, u64>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let key = params![actor_key(core), actor_key(worker)];
    db.execute(
        "DELETE FROM thread_worker_claims WHERE core=?1 AND worker=?2",
        key,
    )?;
    db.execute(
        "DELETE FROM thread_worker_receipts WHERE core=?1 AND worker=?2",
        key,
    )?;
    db.execute("DELETE FROM thread_inbox WHERE core=?1 AND worker=?2", key)?;
    db.execute(
        "DELETE FROM thread_subscriptions WHERE core=?1 AND worker=?2",
        key,
    )?;
    for channel in channels {
        collect_channel(db, core, ThreadId(channel))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Access<'a> {
    pub(crate) kernel: &'a Kernel,
    pub(crate) core: Actor,
}

impl Access<'_> {
    fn session(self) -> bool {
        self.kernel.session_records.contains_key(&self.core)
    }
    pub(crate) fn belongs(self, worker: Actor) -> bool {
        self.kernel.workers.get(&worker) == Some(&self.core)
    }

    fn reads_scope(self, db: &Connection, thread: i64, who: ThreadPrincipal) -> Result<bool> {
        if !self.session() {
            return Ok(false);
        }
        match who {
            ThreadPrincipal::Router => Ok(!is_channel(db, self.core, ThreadId(thread as u64))?
                || subscribed(db, self.core, ThreadId(thread as u64), self.core)?),
            ThreadPrincipal::Worker(w) if self.belongs(w) => {
                subscribed(db, self.core, ThreadId(thread as u64), w)
            }
            ThreadPrincipal::Worker(_) => Ok(false),
        }
    }

    fn may_read(self, db: &Connection, thread: i64, who: ThreadPrincipal) -> Result<bool> {
        Ok(self.reads_scope(db, thread, who)? && has_thread(db, self.core, thread)?)
    }

    fn worker_visible(self, who: ThreadPrincipal, worker: Actor) -> bool {
        self.session()
            && self.belongs(worker)
            && (who == ThreadPrincipal::Router || who == ThreadPrincipal::Worker(worker))
    }

    fn task_actor(self, who: ThreadPrincipal, request: &Request) -> Option<Actor> {
        if !self.session() || request.core != self.core {
            return None;
        }
        let w = self.kernel.jobs.get(request)?.actor;
        (who == ThreadPrincipal::Router || (who == ThreadPrincipal::Worker(w) && self.belongs(w)))
            .then_some(w)
    }

    pub(crate) fn resolves(
        self,
        db: &Connection,
        who: ThreadPrincipal,
        link: &ThreadLink,
    ) -> Result<bool> {
        match link {
            ThreadLink::Thread(id) => match to_key(id.0) {
                Some(key) => self.may_read(db, key, who),
                None => Ok(false),
            },
            ThreadLink::Message(id) => {
                let Some(id) = to_key(id.0) else {
                    return Ok(false);
                };
                let thread = db
                    .query_row(
                        "SELECT thread FROM thread_messages WHERE core=?1 AND id=?2",
                        params![actor_key(self.core), id],
                        |r| r.get(0),
                    )
                    .optional()?;
                match thread {
                    Some(thread) => self.may_read(db, thread, who),
                    None => Ok(false),
                }
            }
            ThreadLink::Worker(w) => Ok(self.worker_visible(who, *w)),
            ThreadLink::Task(r) => Ok(self.task_actor(who, r).is_some()),
        }
    }
}

pub(crate) fn has_subscriber(
    db: &Connection,
    access: Access<'_>,
    thread: ThreadId,
) -> Result<bool> {
    let Some(thread) = to_key(thread.0) else {
        return Ok(false);
    };
    if !access.session() || !has_thread(db, access.core, thread)? {
        return Ok(false);
    }
    let mut query =
        db.prepare_cached("SELECT worker FROM thread_subscriptions WHERE core=?1 AND thread=?2")?;
    let workers = query.query_map(params![actor_key(access.core), thread], |row| {
        row.get::<_, i64>(0)
    })?;
    for w in workers {
        if access.belongs(w? as Actor) {
            return Ok(true);
        }
    }
    Ok(false)
}

struct StoredMessage {
    id: u64,
    thread: u64,
    kind: i64,
    author: i64,
    source_key: String,
    text: String,
    links: String,
}

impl StoredMessage {
    fn decode(self) -> Result<ThreadMessage> {
        let author = match self.kind {
            0 => ThreadPrincipal::Router,
            1 => ThreadPrincipal::Worker(self.author as Actor),
            _ => anyhow::bail!("Invalid stored thread principal"),
        };
        Ok(ThreadMessage {
            id: ThreadMessageId(self.id),
            thread: ThreadId(self.thread),
            author,
            source_key: self.source_key,
            text: self.text,
            links: serde_json::from_str(&self.links)?,
        })
    }
}

fn message_row(r: &Row<'_>) -> rusqlite::Result<StoredMessage> {
    Ok(StoredMessage {
        id: r.get(0)?,
        thread: r.get(1)?,
        kind: r.get(2)?,
        author: r.get(3)?,
        source_key: r.get(4)?,
        text: r.get(5)?,
        links: r.get(6)?,
    })
}

pub(crate) fn find_topic(
    db: &Connection,
    core: Actor,
    topic: &ThreadTopic,
) -> Result<Option<ThreadId>> {
    Ok(db
        .query_row(
            "SELECT id FROM threads WHERE core=?1 AND domain=?2 AND topic_key=?3",
            params![actor_key(core), topic.domain, topic.key],
            |r| Ok(ThreadId(r.get(0)?)),
        )
        .optional()?)
}

pub(crate) fn is_channel(db: &Connection, core: Actor, id: ThreadId) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE core=?1 AND id=?2 AND domain=?3)",
        )?
        .query_row(
            params![actor_key(core), thread_key(id)?, CHANNEL_DOMAIN],
            |r| r.get(0),
        )?)
}

pub(crate) fn is_channel_link(db: &Connection, core: Actor, link: &ThreadLink) -> Result<bool> {
    match link {
        ThreadLink::Thread(id) if to_key(id.0).is_some() => is_channel(db, core, *id),
        ThreadLink::Message(id) => {
            let Some(id) = to_key(id.0) else {
                return Ok(false);
            };
            Ok(db
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM thread_messages m CROSS JOIN threads t
                ON t.core=m.core AND t.id=m.thread WHERE m.core=?1 AND m.id=?2 AND t.domain=?3)",
                )?
                .query_row(params![actor_key(core), id, CHANNEL_DOMAIN], |r| r.get(0))?)
        }
        _ => Ok(false),
    }
}

pub(crate) fn subscribed(db: &Connection, core: Actor, id: ThreadId, actor: Actor) -> Result<bool> {
    Ok(db.prepare_cached("SELECT EXISTS(SELECT 1 FROM thread_subscriptions WHERE core=?1 AND thread=?2 AND worker=?3)")?
        .query_row(params![actor_key(core), thread_key(id)?, actor_key(actor)], |r| r.get(0))?)
}

/// DL.Thread.Channel.subscribe/leave: callers hold the writer transaction.
pub(crate) fn change_member(
    db: &Connection,
    core: Actor,
    id: ThreadId,
    actor: Actor,
    on: bool,
) -> Result<bool> {
    let key = params![actor_key(core), thread_key(id)?, actor_key(actor)];
    if on {
        db.execute(
            "INSERT INTO thread_subscriptions(core,thread,worker) VALUES (?1,?2,?3)
            ON CONFLICT(core,thread,worker) DO NOTHING",
            key,
        )?;
        return Ok(false);
    }
    db.execute(
        "DELETE FROM thread_worker_claims WHERE core=?1 AND thread=?2 AND worker=?3",
        key,
    )?;
    db.execute(
        "DELETE FROM thread_inbox WHERE core=?1 AND thread=?2 AND worker=?3",
        key,
    )?;
    db.execute(
        "DELETE FROM thread_subscriptions WHERE core=?1 AND thread=?2 AND worker=?3",
        key,
    )?;
    collect_channel(db, core, id)
}

fn collect_channel(db: &Connection, core: Actor, id: ThreadId) -> Result<bool> {
    let key = params![actor_key(core), thread_key(id)?];
    let dropped = db.execute(
        "DELETE FROM threads WHERE core=?1 AND id=?2 AND domain=?3 AND NOT EXISTS
        (SELECT 1 FROM thread_subscriptions WHERE core=?1 AND thread=?2)",
        params![actor_key(core), thread_key(id)?, CHANNEL_DOMAIN],
    )? == 1;
    if dropped {
        db.execute(
            "DELETE FROM thread_worker_claims WHERE core=?1 AND thread=?2",
            key,
        )?;
        db.execute(
            "DELETE FROM thread_worker_receipts WHERE core=?1 AND thread=?2",
            key,
        )?;
        db.execute("DELETE FROM thread_inbox WHERE core=?1 AND thread=?2", key)?;
        db.execute(
            "DELETE FROM thread_messages WHERE core=?1 AND thread=?2",
            key,
        )?;
    }
    Ok(dropped)
}

pub(crate) fn history_page(
    db: &Connection,
    core: Actor,
    id: ThreadId,
    after: u64,
    through: u64,
    limit: u32,
) -> Result<Vec<ThreadMessage>> {
    let mut query = db.prepare_cached(
        "SELECT id,thread,author_kind,author,source_key,text,links
        FROM thread_messages INDEXED BY thread_history
        WHERE core=?1 AND thread=?2 AND id>?3 AND id<=?4 ORDER BY id LIMIT ?5",
    )?;
    let rows = query.query_map(
        params![
            actor_key(core),
            thread_key(id)?,
            i64::try_from(after).unwrap_or(i64::MAX),
            i64::try_from(through).unwrap_or(i64::MAX),
            limit
        ],
        message_row,
    )?;
    rows.map(|row| row?.decode()).collect()
}

pub(crate) fn open_topic(db: &Connection, core: Actor, topic: &ThreadTopic) -> Result<ThreadId> {
    ensure!(
        fits(&topic.domain, 128) && fits(&topic.key, 1024),
        "Invalid thread topic"
    );
    if let Some(id) = find_topic(db, core, topic)? {
        return Ok(id);
    }
    db.execute(
        "INSERT INTO threads(core,domain,topic_key) VALUES (?1,?2,?3)",
        params![actor_key(core), topic.domain, topic.key],
    )
    .map_err(id_error)?;
    Ok(ThreadId(db.last_insert_rowid() as u64))
}

fn has_thread(db: &Connection, core: Actor, thread: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM threads WHERE core=?1 AND id=?2)",
        params![actor_key(core), thread],
        |r| r.get(0),
    )?)
}

fn fits(value: &str, limit: usize) -> bool {
    (1..=limit).contains(&value.len())
}
fn page_limit(requested: u32) -> u32 {
    requested.min(128)
}

// Actor keys are compared for equality only. Keep all bits of the kernel ID.
fn actor_key(actor: Actor) -> i64 {
    actor as i64
}
fn to_key(id: u64) -> Option<i64> {
    i64::try_from(id).ok().filter(|id| *id != 0)
}
fn thread_key(id: ThreadId) -> Result<i64> {
    to_key(id.0).context("Thread is unavailable")
}

fn id_error(error: rusqlite::Error) -> anyhow::Error {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        // SQLite uses SQLITE_FULL for an exhausted AUTOINCREMENT and full storage.
        anyhow::Error::new(error).context("Thread index or storage is exhausted")
    } else {
        error.into()
    }
}

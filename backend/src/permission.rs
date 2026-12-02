//! Exact Worker grants; a review changes this ledger, never the Actor log.
use crate::Actor;
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS worker_permission_reviews(
    id INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, worker INTEGER NOT NULL,
    tool TEXT NOT NULL, revision INTEGER NOT NULL, resource TEXT NOT NULL, operation TEXT NOT NULL,
    reason TEXT NOT NULL, approved INTEGER);
CREATE INDEX IF NOT EXISTS worker_permission_review_seek ON worker_permission_reviews(core,id);
CREATE INDEX IF NOT EXISTS worker_permission_review_owner ON worker_permission_reviews(core,worker);
CREATE INDEX IF NOT EXISTS worker_permission_auto_pending ON worker_permission_reviews(core,operation,id)
    WHERE approved IS NULL;
CREATE TABLE IF NOT EXISTS worker_permission_auto_policy(
    core INTEGER NOT NULL, operation TEXT NOT NULL, PRIMARY KEY(core,operation)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS worker_permission_auto_attempts(
    nonce INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, application INTEGER NOT NULL,
    generation INTEGER NOT NULL, deferred INTEGER NOT NULL DEFAULT 0, UNIQUE(core,application));
CREATE TABLE IF NOT EXISTS worker_permission_grants(
    core INTEGER NOT NULL, worker INTEGER NOT NULL, tool TEXT NOT NULL, revision INTEGER NOT NULL,
    resource TEXT NOT NULL, operation TEXT NOT NULL,
    PRIMARY KEY(core,worker,tool,revision,resource,operation)) WITHOUT ROWID;";

pub(crate) fn remove_worker(db: &Connection, core: Actor, worker: Actor) -> Result<()> {
    let key = params![core as i64, worker as i64];
    db.execute(
        "DELETE FROM native_permission_calls WHERE core=?1 AND worker=?2",
        key,
    )?;
    db.execute(
        "DELETE FROM worker_permission_grants WHERE core=?1 AND worker=?2",
        key,
    )?;
    db.execute(
        "DELETE FROM worker_permission_auto_attempts WHERE core=?1 AND application IN
        (SELECT id FROM worker_permission_reviews WHERE core=?1 AND worker=?2)",
        key,
    )?;
    db.execute(
        "DELETE FROM worker_permission_reviews WHERE core=?1 AND worker=?2",
        key,
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOperation {
    RunReadOnly,
    RunWritable,
    Poll,
    Input,
    SaveNote,
}

impl PermissionOperation {
    fn key(self) -> &'static str {
        match self {
            Self::RunReadOnly => "run_read_only",
            Self::RunWritable => "run_writable",
            Self::Poll => "poll",
            Self::Input => "input",
            Self::SaveNote => "save_note",
        }
    }

    fn tool(self) -> (&'static str, u64) {
        match self {
            Self::RunReadOnly | Self::RunWritable => {
                ("exec_command", crate::terminal::terminal_tool_revision())
            }
            Self::Poll | Self::Input => ("write_stdin", crate::terminal::terminal_tool_revision()),
            Self::SaveNote => ("save_note", 1),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionResource {
    Workspace(String),
    Process {
        workspace: String,
        session_id: String,
    },
    Notes,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionScope {
    pub resource: PermissionResource,
    pub operation: PermissionOperation,
}

impl PermissionScope {
    pub(crate) fn valid(&self) -> bool {
        use PermissionOperation::*;
        use PermissionResource::*;
        match (&self.resource, self.operation) {
            (Workspace(path), RunReadOnly | RunWritable) => (1..=16_384).contains(&path.len()),
            (
                Process {
                    workspace,
                    session_id,
                },
                Poll | Input,
            ) => (1..=16_384).contains(&workspace.len()) && (1..=41).contains(&session_id.len()),
            (Notes, SaveNote) => true,
            _ => false,
        }
    }

    pub(crate) fn note() -> Self {
        Self {
            resource: PermissionResource::Notes,
            operation: PermissionOperation::SaveNote,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionApplication {
    pub id: u64,
    pub session: Actor,
    pub worker: Actor,
    pub tool: String,
    pub revision: u64,
    pub scope: PermissionScope,
    pub reason: String,
    pub approved: Option<bool>,
}

impl PermissionApplication {
    pub(crate) fn current_tool(&self) -> bool {
        let (tool, revision) = self.scope.operation.tool();
        self.tool == tool && self.revision == revision && self.scope.valid()
    }
}

pub(crate) const AUTO_NETWORK_TIMEOUT: Duration = Duration::from_secs(20);
const AUTO_LIFETIME: Duration = Duration::from_secs(25);

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Advice {
    Approve,
    Deny,
    Defer,
}

pub(crate) struct AutoTicket {
    pub original: PermissionApplication,
    pub generation: u64,
    pub deadline: Instant,
    nonce: i64,
}

pub(crate) fn allows(
    db: &Connection,
    core: Actor,
    worker: Actor,
    scope: &PermissionScope,
) -> Result<bool> {
    let (tool, revision) = scope.operation.tool();
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM worker_permission_grants
        WHERE core=?1 AND worker=?2 AND tool=?3 AND revision=?4 AND resource=?5 AND operation=?6)",
        )?
        .query_row(
            params![
                core as i64,
                worker as i64,
                tool,
                revision,
                serde_json::to_string(&scope.resource)?,
                scope.operation.key()
            ],
            |r| r.get(0),
        )?)
}

pub(crate) fn submit(
    db: &Connection,
    core: Actor,
    worker: Actor,
    scope: &PermissionScope,
    reason: &str,
) -> Result<u64> {
    ensure!(
        scope.valid() && (1..=4096).contains(&reason.len()),
        "Invalid permission request"
    );
    let (tool, revision) = scope.operation.tool();
    db.execute("INSERT INTO worker_permission_reviews(core,worker,tool,revision,resource,operation,reason) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![core as i64,worker as i64,tool,revision,serde_json::to_string(&scope.resource)?,scope.operation.key(),reason])?;
    Ok(db.last_insert_rowid() as u64)
}

type Fields = (u64, i64, String, u64, String, String, String, Option<bool>);

fn fields(row: &rusqlite::Row<'_>) -> rusqlite::Result<Fields> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

fn decode(
    core: Actor,
    (id, worker, tool, revision, resource, operation, reason, approved): Fields,
) -> Result<PermissionApplication> {
    let operation = match operation.as_str() {
        "run_read_only" => PermissionOperation::RunReadOnly,
        "run_writable" => PermissionOperation::RunWritable,
        "poll" => PermissionOperation::Poll,
        "input" => PermissionOperation::Input,
        "save_note" => PermissionOperation::SaveNote,
        _ => anyhow::bail!("Invalid stored permission operation"),
    };
    Ok(PermissionApplication {
        id,
        session: core,
        worker: worker as Actor,
        tool,
        revision,
        scope: PermissionScope {
            resource: serde_json::from_str(&resource)?,
            operation,
        },
        reason,
        approved,
    })
}

pub(crate) fn page(
    db: &Connection,
    core: Actor,
    after: u64,
    limit: u32,
) -> Result<Vec<PermissionApplication>> {
    let mut stmt = db.prepare_cached(
        "SELECT id,worker,tool,revision,resource,operation,reason,approved
        FROM worker_permission_reviews WHERE core=?1 AND id>?2 ORDER BY id LIMIT ?3",
    )?;
    stmt.query_map(
        params![
            core as i64,
            i64::try_from(after).unwrap_or(i64::MAX),
            limit.min(32)
        ],
        fields,
    )?
    .map(|row| decode(core, row?))
    .collect()
}

pub(crate) fn review(
    db: &mut Connection,
    core: Actor,
    id: u64,
    allow: bool,
    ceiling: impl FnOnce(&PermissionApplication) -> bool,
) -> Result<Option<bool>> {
    let tx = db.transaction()?;
    let Some(a) = pending(&tx, core, id)? else {
        return Ok(None);
    };
    let approved = allow && a.current_tool() && ceiling(&a);
    write_review(&tx, &a, approved)?;
    tx.commit()?;
    Ok(Some(approved))
}

fn pending(db: &Connection, core: Actor, id: u64) -> Result<Option<PermissionApplication>> {
    let Ok(id) = i64::try_from(id) else {
        return Ok(None);
    };
    db.query_row(
        "SELECT id,worker,tool,revision,resource,operation,reason,approved
        FROM worker_permission_reviews WHERE core=?1 AND id=?2 AND approved IS NULL",
        params![core as i64, id],
        fields,
    )
    .optional()?
    .map(|row| decode(core, row))
    .transpose()
}

fn write_review(tx: &Connection, a: &PermissionApplication, approved: bool) -> Result<()> {
    let core = a.session as i64;
    if approved {
        tx.execute("INSERT INTO worker_permission_grants VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT DO NOTHING",
            params![core,a.worker as i64,a.tool,a.revision,serde_json::to_string(&a.scope.resource)?,a.scope.operation.key()])?;
    }
    ensure!(tx.execute(
        "UPDATE worker_permission_reviews SET approved=?3 WHERE core=?1 AND id=?2 AND approved IS NULL",
        params![core, a.id, approved],
    )? == 1, "Permission application is no longer pending");
    tx.execute(
        "DELETE FROM worker_permission_auto_attempts WHERE core=?1 AND application=?2",
        params![core, a.id],
    )?;
    Ok(())
}

pub(crate) fn set_auto_rule(
    db: &mut Connection,
    core: Actor,
    op: PermissionOperation,
    enabled: bool,
) -> Result<()> {
    let tx = db.transaction()?;
    let key = params![core as i64, op.key()];
    let changed = if enabled {
        tx.execute(
            "INSERT INTO worker_permission_auto_policy VALUES (?1,?2) ON CONFLICT DO NOTHING",
            key,
        )?
    } else {
        tx.execute(
            "DELETE FROM worker_permission_auto_policy WHERE core=?1 AND operation=?2",
            key,
        )?
    };
    if changed != 0 {
        tx.execute("DELETE FROM worker_permission_auto_attempts WHERE core=?1 AND deferred=0 AND application IN
            (SELECT id FROM worker_permission_reviews WHERE core=?1 AND operation=?2 AND approved IS NULL)", key)?;
    }
    tx.commit()?;
    Ok(())
}

fn enabled(db: &Connection, a: &PermissionApplication) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM worker_permission_auto_policy WHERE core=?1 AND operation=?2)",
        params![a.session as i64, a.scope.operation.key()],
        |r| r.get(0),
    )?)
}

pub(crate) fn next_auto(
    db: &Connection,
    mut active: impl FnMut(Actor) -> bool,
) -> Result<Option<(Actor, u64)>> {
    let mut stmt = db.prepare_cached("SELECT p.core,(SELECT a.id FROM worker_permission_reviews a
        WHERE a.core=p.core AND a.operation=p.operation AND a.approved IS NULL
        AND NOT EXISTS(SELECT 1 FROM worker_permission_auto_attempts c WHERE c.core=a.core AND c.application=a.id)
        ORDER BY a.id LIMIT 1) AS application FROM worker_permission_auto_policy p ORDER BY application")?;
    for row in stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)? as Actor, r.get::<_, Option<u64>>(1)?))
    })? {
        let (core, id) = row?;
        if let Some(id) = id
            && active(core)
        {
            return Ok(Some((core, id)));
        }
    }
    Ok(None)
}

pub(crate) fn claim_auto(
    db: &mut Connection,
    core: Actor,
    id: u64,
    generation: u64,
) -> Result<Option<AutoTicket>> {
    let now = Instant::now();
    let tx = db.transaction()?;
    let Some(original) = pending(&tx, core, id)? else {
        return Ok(None);
    };
    if !enabled(&tx, &original)? {
        return Ok(None);
    }
    let inserted = tx.execute(
        "INSERT INTO worker_permission_auto_attempts(core,application,generation) VALUES (?1,?2,?3)
        ON CONFLICT(core,application) DO NOTHING",
        params![core as i64, id, generation],
    )?;
    if inserted != 1 {
        return Ok(None);
    }
    let ticket = AutoTicket {
        original,
        generation,
        deadline: now + AUTO_LIFETIME,
        nonce: tx.last_insert_rowid(),
    };
    tx.commit()?;
    Ok(Some(ticket))
}

pub(crate) fn settle_auto(
    db: &mut Connection,
    t: &AutoTicket,
    hint: Advice,
    eligible: impl FnOnce(&PermissionApplication) -> bool,
) -> Result<()> {
    let tx = db.transaction()?;
    let core = t.original.session;
    let id = t.original.id;
    let current: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM worker_permission_auto_attempts
        WHERE nonce=?1 AND core=?2 AND application=?3 AND generation=?4 AND deferred=0)",
        params![t.nonce, core as i64, id, t.generation],
        |r| r.get(0),
    )?;
    if !current {
        return Ok(());
    }
    let Some(a) = pending(&tx, core, id)? else {
        return Ok(());
    };
    if a != t.original {
        return Ok(());
    }
    let hint =
        if enabled(&tx, &a)? && a.current_tool() && eligible(&a) && Instant::now() < t.deadline {
            hint
        } else {
            Advice::Defer
        };
    match hint {
        Advice::Approve | Advice::Deny => write_review(&tx, &a, matches!(hint, Advice::Approve))?,
        Advice::Defer => {
            tx.execute(
                "UPDATE worker_permission_auto_attempts SET deferred=1 WHERE nonce=?1",
                [t.nonce],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn recover_auto(db: &Connection) -> Result<()> {
    db.execute(
        "DELETE FROM worker_permission_auto_attempts WHERE deferred=0",
        [],
    )?;
    Ok(())
}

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
CREATE INDEX IF NOT EXISTS worker_permission_auto_queue ON worker_permission_reviews(id)
    WHERE operation='write' AND approved IS NULL;
CREATE TABLE IF NOT EXISTS worker_permission_auto_policy(
    core INTEGER NOT NULL, operation TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY(core,operation)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS worker_permission_auto_attempts(
    nonce INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, application INTEGER NOT NULL,
    generation INTEGER NOT NULL, deferred INTEGER NOT NULL DEFAULT 0, UNIQUE(core,application));
CREATE TABLE IF NOT EXISTS worker_permission_grants(
    core INTEGER NOT NULL, worker INTEGER NOT NULL, tool TEXT NOT NULL, revision INTEGER NOT NULL,
    resource TEXT NOT NULL, operation TEXT NOT NULL,
    PRIMARY KEY(core,worker,tool,revision,resource,operation)) WITHOUT ROWID;";

/// Keep existing write decisions and policies; non-write policies are obsolete.
pub(crate) const RETIRE_LEGACY_REVIEWS: &str = "
DELETE FROM worker_permission_grants WHERE operation <> 'write';
DELETE FROM worker_permission_auto_policy WHERE operation <> 'write';
DELETE FROM worker_permission_auto_attempts WHERE application IN
    (SELECT id FROM worker_permission_reviews WHERE operation <> 'write');
DELETE FROM native_permission_calls WHERE application IN
    (SELECT id FROM worker_permission_reviews WHERE operation <> 'write');
DELETE FROM worker_permission_reviews WHERE operation <> 'write';";

pub(crate) fn ensure_auto_policy(db: &Connection) -> Result<()> {
    let has_enabled: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('worker_permission_auto_policy') WHERE name='enabled')",
        [],
        |r| r.get(0),
    )?;
    if !has_enabled {
        // A row in the old table always meant automatic review was enabled.
        db.execute_batch("ALTER TABLE worker_permission_auto_policy ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1;")?;
    }
    Ok(())
}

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

fn tool_id() -> (&'static str, u64) {
    ("bash", crate::terminal::terminal_tool_revision())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionResource {
    Path(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionScope {
    /// One host path that this Worker may write in later terminal launches.
    pub resource: PermissionResource,
}

impl PermissionScope {
    pub(crate) fn valid(&self) -> bool {
        let PermissionResource::Path(path) = &self.resource;
        (1..=16_384).contains(&path.len())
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
        let (tool, revision) = tool_id();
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

/// AgentPermission.launchScopes before the host ceiling: this Worker's own
/// grants for the current terminal tool revision, in a stable order.
pub(crate) fn launch_scopes(
    db: &Connection,
    core: Actor,
    worker: Actor,
) -> Result<Vec<PermissionScope>> {
    let mut stmt = db.prepare_cached(
        "SELECT resource FROM worker_permission_grants
        WHERE core=?1 AND worker=?2 AND tool='bash' AND revision=?3 AND operation='write' ORDER BY resource",
    )?;
    let rows = stmt.query_map(
        params![
            core as i64,
            worker as i64,
            crate::terminal::terminal_tool_revision()
        ],
        |r| r.get::<_, String>(0),
    )?;
    rows.map(|row| {
        Ok(PermissionScope {
            resource: serde_json::from_str(&row?)?,
        })
    })
    .collect()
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
    let (tool, revision) = tool_id();
    db.execute("INSERT INTO worker_permission_reviews(core,worker,tool,revision,resource,operation,reason) VALUES (?1,?2,?3,?4,?5,'write',?6)",
        params![core as i64,worker as i64,tool,revision,serde_json::to_string(&scope.resource)?,reason])?;
    Ok(db.last_insert_rowid() as u64)
}

type Fields = (u64, i64, String, u64, String, String, Option<bool>);

fn fields(row: &rusqlite::Row<'_>) -> rusqlite::Result<Fields> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn decode(
    core: Actor,
    (id, worker, tool, revision, resource, reason, approved): Fields,
) -> Result<PermissionApplication> {
    Ok(PermissionApplication {
        id,
        session: core,
        worker: worker as Actor,
        tool,
        revision,
        scope: PermissionScope {
            resource: serde_json::from_str(&resource)?,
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
        "SELECT id,worker,tool,revision,resource,reason,approved
        FROM worker_permission_reviews WHERE core=?1 AND id>?2 AND operation='write' ORDER BY id LIMIT ?3",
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
        "SELECT id,worker,tool,revision,resource,reason,approved
        FROM worker_permission_reviews WHERE core=?1 AND id=?2 AND operation='write' AND approved IS NULL",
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
        tx.execute("INSERT INTO worker_permission_grants VALUES (?1,?2,?3,?4,?5,'write') ON CONFLICT DO NOTHING",
            params![core,a.worker as i64,a.tool,a.revision,serde_json::to_string(&a.scope.resource)?])?;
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

pub(crate) fn auto_review_enabled(db: &Connection, core: Actor) -> Result<bool> {
    Ok(terminal_mode(db, core)? == crate::TerminalMode::Automatic)
}

pub(crate) fn terminal_mode(db: &Connection, core: Actor) -> Result<crate::TerminalMode> {
    use crate::TerminalMode::*;
    Ok(match db.query_row(
        "SELECT COALESCE((SELECT enabled FROM worker_permission_auto_policy WHERE core=?1 AND operation='write'), 1)",
        [core as i64],
        |r| r.get::<_, u8>(0),
    )? {
        0 => Manual,
        1 => Automatic,
        2 => FullAccess,
        _ => anyhow::bail!("Invalid saved terminal mode"),
    })
}

pub(crate) fn set_auto_rule(db: &mut Connection, core: Actor, enabled: bool) -> Result<()> {
    use crate::TerminalMode::*;
    set_terminal_mode(db, core, if enabled { Automatic } else { Manual })
}

pub(crate) fn save_terminal_mode(
    db: &Connection,
    core: Actor,
    mode: crate::TerminalMode,
) -> Result<()> {
    let value = match mode {
        crate::TerminalMode::Manual => 0,
        crate::TerminalMode::Automatic => 1,
        crate::TerminalMode::FullAccess => 2,
    };
    db.execute(
        "INSERT INTO worker_permission_auto_policy(core,operation,enabled) VALUES (?1,'write',?2)
         ON CONFLICT(core,operation) DO UPDATE SET enabled=excluded.enabled",
        params![core, value],
    )?;
    Ok(())
}

pub(crate) fn set_terminal_mode(
    db: &mut Connection,
    core: Actor,
    mode: crate::TerminalMode,
) -> Result<()> {
    let tx = db.transaction()?;
    if terminal_mode(&tx, core)? != mode {
        save_terminal_mode(&tx, core, mode)?;
        tx.execute("DELETE FROM worker_permission_auto_attempts WHERE core=?1 AND deferred=0 AND application IN
            (SELECT id FROM worker_permission_reviews WHERE core=?1 AND operation='write' AND approved IS NULL)", [core as i64])?;
        if mode == crate::TerminalMode::FullAccess {
            close_pending_in(&tx, Some(core))?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// End pending reviews without minting grants when their sandbox is disabled.
pub(crate) fn close_pending(db: &mut Connection, core: Option<Actor>) -> Result<bool> {
    let tx = db.transaction()?;
    let changed = close_pending_in(&tx, core)?;
    tx.commit()?;
    Ok(changed)
}

fn close_pending_in(db: &Connection, core: Option<Actor>) -> Result<bool> {
    db.execute("DELETE FROM worker_permission_auto_attempts WHERE application IN
        (SELECT id FROM worker_permission_reviews WHERE operation='write' AND approved IS NULL AND (?1 IS NULL OR core=?1))", [core])?;
    Ok(db.execute(
        "UPDATE worker_permission_reviews SET approved=0
        WHERE operation='write' AND approved IS NULL AND (?1 IS NULL OR core=?1)",
        [core],
    )? != 0)
}

pub(crate) fn next_auto(
    db: &Connection,
    mut active: impl FnMut(Actor) -> bool,
) -> Result<Option<(Actor, u64)>> {
    let mut stmt = db.prepare_cached("SELECT a.core,a.id FROM worker_permission_reviews a
        WHERE a.operation='write' AND a.approved IS NULL
        AND NOT EXISTS(SELECT 1 FROM worker_permission_auto_policy p WHERE p.core=a.core AND p.operation='write' AND p.enabled<>1)
        AND NOT EXISTS(SELECT 1 FROM worker_permission_auto_attempts c WHERE c.core=a.core AND c.application=a.id)
        ORDER BY a.id")?;
    for row in stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)? as Actor, r.get::<_, u64>(1)?))
    })? {
        let (core, id) = row?;
        if active(core) {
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
    if !auto_review_enabled(&tx, core)? {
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
    let hint = if auto_review_enabled(&tx, a.session)?
        && a.current_tool()
        && eligible(&a)
        && Instant::now() < t.deadline
    {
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

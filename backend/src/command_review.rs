//! SQLite translation of `DL.CommandReview.verified` and `DL.Terminal.Mode`.
//! Reviews mutate only the command-review and command-memory ledgers; approved
//! commands are consumed atomically on the woken Worker turn inside `Issue`.

use crate::{
    agent_tool::{McpCorrelation, StrictValue},
    command_memory::{self, CommandRule},
    kernel::{Actor, Request, SessionBinding, Turn},
    mcp::WorkerReceipt,
};
use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[cfg(not(target_family = "wasm"))]
use std::time::{Duration, Instant};
#[cfg(target_family = "wasm")]
use web_time::{Duration, Instant};

pub const WAIT_REASON: &str = "command-review";
pub const AUTO_NETWORK_TIMEOUT: Duration = Duration::from_secs(20);
pub const AUTO_LIFETIME: Duration = Duration::from_secs(25);

pub const DEFAULT_RISK_REASON: &str = "Command blocked by automatic risk review.";
pub const TIMEOUT_RISK_REASON: &str = "Command auto-review did not complete in time.";
pub const DENIED_BY_OWNER_REASON: &str = "Command denied by user.";
pub const MODE_CHANGED_REASON: &str = "Terminal mode changed before review completed.";

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS terminal_session_modes(
    core INTEGER PRIMARY KEY,
    mode TEXT NOT NULL CHECK(mode IN ('automatic','confirm','full_access'))
);
CREATE TABLE IF NOT EXISTS command_reviews(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    core INTEGER NOT NULL,
    worker INTEGER NOT NULL,
    request TEXT NOT NULL,
    source_turn TEXT NOT NULL,
    alias TEXT NOT NULL,
    correlation TEXT NOT NULL,
    invocation TEXT NOT NULL,
    cmd TEXT NOT NULL,
    workdir TEXT,
    phase TEXT NOT NULL CHECK(phase IN ('pending_auto','pending_owner','approved','dispatched','rejected')),
    reason TEXT,
    UNIQUE(core, request, worker, correlation)
);
CREATE INDEX IF NOT EXISTS command_reviews_session
    ON command_reviews(core, id);
CREATE INDEX IF NOT EXISTS command_reviews_task
    ON command_reviews(core, request, worker, id);
CREATE INDEX IF NOT EXISTS command_reviews_owner
    ON command_reviews(core, worker, id);
CREATE INDEX IF NOT EXISTS command_reviews_auto_pending
    ON command_reviews(id) WHERE phase = 'pending_auto';
CREATE TABLE IF NOT EXISTS command_review_auto_attempts(
    nonce INTEGER PRIMARY KEY AUTOINCREMENT,
    core INTEGER NOT NULL,
    review_id INTEGER NOT NULL,
    original_cmd TEXT NOT NULL,
    generation INTEGER NOT NULL,
    UNIQUE(core, review_id)
);";

/// `DL.Terminal.Mode`: direct terminal execution modes without OS filesystem
/// write sandboxing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalMode {
    #[default]
    Automatic,
    Confirm,
    FullAccess,
}

impl TerminalMode {
    /// `DL.Terminal.needsCommandReview`.
    pub const fn needs_command_review(self) -> bool {
        matches!(self, Self::Automatic | Self::Confirm)
    }

    /// `DL.Terminal.asksOwnerOnRisk`.
    pub const fn asks_owner_on_risk(self) -> bool {
        matches!(self, Self::Confirm)
    }
}

/// `DL.CommandReview.Verdict`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandReviewVerdict {
    ApproveRemember(CommandRule),
    ApproveOnce,
    Risk(String),
}

impl CommandReviewVerdict {
    pub fn timeout_risk() -> Self {
        Self::Risk(TIMEOUT_RISK_REASON.to_owned())
    }
}

/// `DL.CommandReview.OwnerDecision`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandReviewDecision {
    ApproveOnce,
    ApproveRemember,
    Deny,
}

/// Public snapshot item for a pending Owner confirmation in `Confirm` mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCommandReview {
    pub id: u64,
    pub session: Actor,
    pub worker: Actor,
    pub cmd: String,
    pub workdir: Option<String>,
    pub reason: String,
}

/// `DL.CommandReview.Ticket`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoReviewTicket {
    pub session: Actor,
    pub review_id: u64,
    pub worker: Actor,
    pub cmd: String,
    pub workdir: Option<String>,
    pub generation: u64,
    pub deadline: Instant,
    nonce: i64,
}

/// `DL.CommandReview.GateOutcome`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateOutcome {
    ExecuteNow,
    Staged(u64),
}

#[derive(Debug)]
pub(crate) struct StagedCommand {
    pub id: u64,
    pub session: Actor,
    pub worker: Actor,
    pub request: Request,
    pub turn: Turn,
    pub selection: crate::native_terminal::Selection,
    pub cmd: String,
    pub workdir: Option<String>,
}

#[derive(Debug)]
pub(crate) enum TaskReviewState {
    Waiting,
    Approved(StagedCommand),
    None,
}

struct Savepoint<'a> {
    db: &'a Connection,
    committed: bool,
}

impl<'a> Savepoint<'a> {
    fn begin(db: &'a Connection) -> Result<Self> {
        db.execute_batch("SAVEPOINT dl_command_review;")?;
        Ok(Self {
            db,
            committed: false,
        })
    }

    fn commit(mut self) -> Result<()> {
        self.db
            .execute_batch("RELEASE SAVEPOINT dl_command_review;")?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Savepoint<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.db.execute_batch(
                "ROLLBACK TO SAVEPOINT dl_command_review; RELEASE SAVEPOINT dl_command_review;",
            );
        }
    }
}

fn encode_mode(mode: TerminalMode) -> &'static str {
    match mode {
        TerminalMode::Automatic => "automatic",
        TerminalMode::Confirm => "confirm",
        TerminalMode::FullAccess => "full_access",
    }
}

fn decode_mode(raw: &str) -> Result<TerminalMode> {
    match raw {
        "automatic" => Ok(TerminalMode::Automatic),
        "confirm" => Ok(TerminalMode::Confirm),
        "full_access" => Ok(TerminalMode::FullAccess),
        other => bail!("Invalid saved terminal mode: {other}"),
    }
}

/// Migrate saved Session terminal modes from legacy `worker_permission_auto_policy`
/// (`0 -> Confirm`, `1 -> Automatic`, `2 -> FullAccess`) and drop all 5 retired
/// `worker_permission_*` / `native_permission_calls` tables.
pub fn migrate_legacy_tables(db: &Connection) -> Result<()> {
    let sp = Savepoint::begin(db)?;
    let has_legacy_policy: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'worker_permission_auto_policy'
         )",
        [],
        |r| r.get(0),
    )?;
    if has_legacy_policy {
        let has_enabled: bool = db.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM pragma_table_info('worker_permission_auto_policy')
                 WHERE name = 'enabled'
             )",
            [],
            |r| r.get(0),
        )?;
        if has_enabled {
            db.execute_batch(
                "INSERT INTO terminal_session_modes(core, mode)
                 SELECT core, CASE enabled
                     WHEN 0 THEN 'confirm'
                     WHEN 2 THEN 'full_access'
                     ELSE 'automatic'
                 END
                 FROM worker_permission_auto_policy
                 WHERE operation = 'write'
                 ON CONFLICT(core) DO NOTHING;",
            )?;
        } else {
            db.execute_batch(
                "INSERT INTO terminal_session_modes(core, mode)
                 SELECT core, 'automatic'
                 FROM worker_permission_auto_policy
                 WHERE operation = 'write'
                 ON CONFLICT(core) DO NOTHING;",
            )?;
        }
    }
    db.execute_batch(
        "DROP TABLE IF EXISTS native_permission_calls;
         DROP TABLE IF EXISTS legacy_native_permission_calls;
         DROP TABLE IF EXISTS worker_permission_auto_attempts;
         DROP TABLE IF EXISTS worker_permission_grants;
         DROP TABLE IF EXISTS worker_permission_reviews;
         DROP TABLE IF EXISTS worker_permission_auto_policy;",
    )?;
    sp.commit()
}

/// `DL.CommandReview.normalizeReason`.
pub fn normalize_reason(fallback: &str, raw: &str) -> String {
    let trimmed = raw.trim_matches([' ', '\t', '\r', '\n']);
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// `DL.CommandReview.sessionMode` (`DL.Terminal.effectiveMode`).
pub fn session_mode(db: &Connection, core: Actor) -> Result<TerminalMode> {
    let saved: Option<String> = db
        .query_row(
            "SELECT mode FROM terminal_session_modes WHERE core = ?1",
            [core],
            |r| r.get(0),
        )
        .optional()?;
    match saved.as_deref() {
        None => Ok(TerminalMode::Automatic),
        Some(raw) => decode_mode(raw),
    }
}

/// `DL.CommandReview.setMode`.
pub fn set_session_mode(db: &Connection, core: Actor, mode: TerminalMode) -> Result<()> {
    let sp = Savepoint::begin(db)?;
    db.execute(
        "INSERT INTO terminal_session_modes(core, mode) VALUES (?1, ?2)
         ON CONFLICT(core) DO UPDATE SET mode = excluded.mode",
        params![core, encode_mode(mode)],
    )?;
    db.execute(
        "DELETE FROM command_review_auto_attempts WHERE core = ?1",
        [core],
    )?;
    match mode {
        TerminalMode::Automatic => {
            db.execute(
                "UPDATE command_reviews
                 SET phase = 'rejected', reason = COALESCE(reason, ?2)
                 WHERE core = ?1 AND phase = 'pending_owner'",
                params![core, DEFAULT_RISK_REASON],
            )?;
        }
        TerminalMode::FullAccess => {
            db.execute(
                "UPDATE command_reviews
                 SET phase = 'rejected', reason = ?2
                 WHERE core = ?1 AND phase IN ('pending_auto', 'pending_owner')",
                params![core, MODE_CHANGED_REASON],
            )?;
        }
        TerminalMode::Confirm => {}
    }
    sp.commit()
}

/// Pure read-only check corresponding to the `DL.CommandReview.evaluateGate`
/// predicate before staging a review row.
pub fn needs_review(
    db: &Connection,
    core: Actor,
    binding: SessionBinding,
    cmd: &str,
) -> Result<bool> {
    if !session_mode(db, core)?.needs_command_review() {
        return Ok(false);
    }
    let scope = command_memory::scope_of_binding(core, binding);
    Ok(!command_memory::matches_db(db, scope, cmd)?)
}

pub(crate) fn correlation_used(
    db: &Connection,
    request: &Request,
    worker: Actor,
    correlation: &McpCorrelation,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM command_reviews
             WHERE (core, request, worker, correlation) = (?1, ?2, ?3, ?4)
         )",
        params![
            request.core,
            serde_json::to_string(request)?,
            worker,
            serde_json::to_string(correlation)?,
        ],
        |r| r.get(0),
    )?)
}

/// `DL.CommandReview.evaluateGate`.
pub(crate) fn stage_review(
    db: &Connection,
    binding: SessionBinding,
    request: &Request,
    turn: Turn,
    selection: &crate::native_terminal::Selection,
) -> Result<GateOutcome> {
    let Some(cmd) = selection
        .invocation
        .arguments
        .get("cmd")
        .and_then(|v| v.as_str())
    else {
        return Ok(GateOutcome::ExecuteNow);
    };
    let workdir = selection
        .invocation
        .arguments
        .get("workdir")
        .and_then(|v| v.as_str());
    let sp = Savepoint::begin(db)?;
    if !needs_review(db, request.core, binding, cmd)? {
        return Ok(GateOutcome::ExecuteNow);
    }
    db.execute(
        "INSERT INTO command_reviews(
             core, worker, request, source_turn, alias, correlation,
             invocation, cmd, workdir, phase, reason
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'pending_auto', NULL)",
        params![
            request.core,
            turn.actor,
            serde_json::to_string(request)?,
            serde_json::to_string(&turn)?,
            &selection.alias,
            serde_json::to_string(&selection.correlation)?,
            serde_json::to_string(&selection.invocation)?,
            cmd,
            workdir,
        ],
    )?;
    let id = u64::try_from(db.last_insert_rowid())?;
    sp.commit()?;
    Ok(GateOutcome::Staged(id))
}

/// List pending Owner confirmations (`phase = 'pending_owner'`) for `core`.
pub fn pending_for_owner(db: &Connection, core: Actor) -> Result<Vec<PendingCommandReview>> {
    let mut stmt = db.prepare_cached(
        "SELECT id, worker, cmd, workdir, COALESCE(reason, ?2)
         FROM command_reviews
         WHERE core = ?1 AND phase = 'pending_owner'
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![core, DEFAULT_RISK_REASON], |row| {
        Ok(PendingCommandReview {
            id: row.get(0)?,
            session: core,
            worker: row.get(1)?,
            cmd: row.get(2)?,
            workdir: row.get(3)?,
            reason: row.get(4)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

/// `DL.CommandReview.settleOwner`: mutates only the command-review and
/// command-memory ledgers; never spawns or executes a process directly.
#[allow(clippy::too_many_arguments)]
pub fn settle_owner(
    db: &Connection,
    foreground: bool,
    online: bool,
    active: bool,
    binding: SessionBinding,
    core: Actor,
    id: u64,
    decision: CommandReviewDecision,
    live_worker: impl FnOnce(Actor, Actor) -> bool,
) -> Result<bool> {
    if !foreground || !online || !active {
        return Ok(false);
    }
    let sp = Savepoint::begin(db)?;
    let Some((worker, cmd)) = db
        .query_row(
            "SELECT worker, cmd FROM command_reviews
             WHERE core = ?1 AND id = ?2 AND phase = 'pending_owner'",
            params![core, id],
            |r| Ok((r.get::<_, Actor>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(false);
    };
    if !live_worker(core, worker) {
        return Ok(false);
    }
    db.execute(
        "DELETE FROM command_review_auto_attempts WHERE core = ?1 AND review_id = ?2",
        params![core, id],
    )?;
    match decision {
        CommandReviewDecision::Deny => {
            db.execute(
                "UPDATE command_reviews
                 SET phase = 'rejected', reason = ?3
                 WHERE core = ?1 AND id = ?2 AND phase = 'pending_owner'",
                params![core, id, DENIED_BY_OWNER_REASON],
            )?;
        }
        CommandReviewDecision::ApproveOnce => {
            db.execute(
                "UPDATE command_reviews
                 SET phase = 'approved', reason = NULL
                 WHERE core = ?1 AND id = ?2 AND phase = 'pending_owner'",
                params![core, id],
            )?;
        }
        CommandReviewDecision::ApproveRemember => {
            let scope = command_memory::scope_of_binding(core, binding);
            if let Some(rule) = command_memory::derive_owner_rule(&cmd) {
                command_memory::remember_db(db, scope, &rule)?;
            }
            db.execute(
                "UPDATE command_reviews
                 SET phase = 'approved', reason = NULL
                 WHERE core = ?1 AND id = ?2 AND phase = 'pending_owner'",
                params![core, id],
            )?;
        }
    }
    sp.commit()?;
    Ok(true)
}

/// Find the next unclaimed `pending_auto` review in an eligible active Session
/// whose mode requires command review (`Automatic` or `Confirm`).
pub fn next_pending_auto(
    db: &Connection,
    mut eligible_session: impl FnMut(Actor) -> bool,
) -> Result<Option<(Actor, u64)>> {
    let mut stmt = db.prepare_cached(
        "SELECT r.core, r.id
         FROM command_reviews r
         LEFT JOIN terminal_session_modes m ON m.core = r.core
         WHERE r.phase = 'pending_auto'
           AND COALESCE(m.mode, 'automatic') IN ('automatic', 'confirm')
           AND NOT EXISTS(
               SELECT 1 FROM command_review_auto_attempts c
               WHERE c.core = r.core AND c.review_id = r.id
           )
         ORDER BY r.id ASC",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let core: Actor = row.get(0)?;
        let id: u64 = row.get(1)?;
        if eligible_session(core) {
            return Ok(Some((core, id)));
        }
    }
    Ok(None)
}

/// `DL.CommandReview.claimAuto`.
#[allow(clippy::too_many_arguments)]
pub fn claim_auto(
    db: &Connection,
    foreground: bool,
    online: bool,
    active: bool,
    configured: bool,
    generation: u64,
    core: Actor,
    id: u64,
) -> Result<Option<AutoReviewTicket>> {
    if !foreground || !online || !active || !configured {
        return Ok(None);
    }
    let now = Instant::now();
    let sp = Savepoint::begin(db)?;
    if !session_mode(db, core)?.needs_command_review() {
        return Ok(None);
    }
    let Some((worker, cmd, workdir)) = db
        .query_row(
            "SELECT worker, cmd, workdir FROM command_reviews
             WHERE core = ?1 AND id = ?2 AND phase = 'pending_auto'",
            params![core, id],
            |r| {
                Ok((
                    r.get::<_, Actor>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let inserted = db.execute(
        "INSERT INTO command_review_auto_attempts(core, review_id, original_cmd, generation)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(core, review_id) DO NOTHING",
        params![core, id, &cmd, generation],
    )?;
    if inserted != 1 {
        return Ok(None);
    }
    let nonce = db.last_insert_rowid();
    if nonce <= 0 {
        return Ok(None);
    }
    sp.commit()?;
    Ok(Some(AutoReviewTicket {
        session: core,
        review_id: id,
        worker,
        cmd,
        workdir,
        generation,
        deadline: now + AUTO_LIFETIME,
        nonce,
    }))
}

/// `DL.CommandReview.settleAuto`.
#[allow(clippy::too_many_arguments)]
pub fn settle_auto(
    db: &Connection,
    foreground: bool,
    online: bool,
    active: bool,
    binding: SessionBinding,
    generation: u64,
    ticket: &AutoReviewTicket,
    verdict: CommandReviewVerdict,
    live_worker: impl FnOnce(Actor, Actor) -> bool,
) -> Result<bool> {
    if !foreground || ticket.generation != generation {
        return Ok(false);
    }
    let sp = Savepoint::begin(db)?;
    let lease_matches: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM command_review_auto_attempts
             WHERE nonce = ?1 AND core = ?2 AND review_id = ?3
               AND original_cmd = ?4 AND generation = ?5
         )",
        params![
            ticket.nonce,
            ticket.session,
            ticket.review_id,
            &ticket.cmd,
            ticket.generation,
        ],
        |r| r.get(0),
    )?;
    if !lease_matches {
        return Ok(false);
    }
    let Some((row_worker, row_cmd)) = db
        .query_row(
            "SELECT worker, cmd FROM command_reviews
             WHERE core = ?1 AND id = ?2 AND phase = 'pending_auto'",
            params![ticket.session, ticket.review_id],
            |r| Ok((r.get::<_, Actor>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(false);
    };
    if row_cmd != ticket.cmd {
        return Ok(false);
    }
    db.execute(
        "DELETE FROM command_review_auto_attempts WHERE core = ?1 AND review_id = ?2",
        params![ticket.session, ticket.review_id],
    )?;

    let effective = if online
        && active
        && live_worker(ticket.session, row_worker)
        && Instant::now() < ticket.deadline
    {
        verdict
    } else {
        CommandReviewVerdict::timeout_risk()
    };

    let mode = session_mode(db, ticket.session)?;
    match effective {
        CommandReviewVerdict::ApproveRemember(rule) => {
            if mode.needs_command_review() {
                let norm = command_memory::normalize_rule(&rule);
                if command_memory::valid_rule(&norm)
                    && command_memory::matches_command(std::slice::from_ref(&norm), &row_cmd)
                {
                    let scope = command_memory::scope_of_binding(ticket.session, binding);
                    command_memory::remember_db(db, scope, &norm)?;
                }
                db.execute(
                    "UPDATE command_reviews
                     SET phase = 'approved', reason = NULL
                     WHERE core = ?1 AND id = ?2 AND phase = 'pending_auto'",
                    params![ticket.session, ticket.review_id],
                )?;
            } else {
                db.execute(
                    "UPDATE command_reviews
                     SET phase = 'rejected', reason = ?3
                     WHERE core = ?1 AND id = ?2 AND phase = 'pending_auto'",
                    params![ticket.session, ticket.review_id, MODE_CHANGED_REASON],
                )?;
            }
        }
        CommandReviewVerdict::ApproveOnce => {
            if mode.needs_command_review() {
                db.execute(
                    "UPDATE command_reviews
                     SET phase = 'approved', reason = NULL
                     WHERE core = ?1 AND id = ?2 AND phase = 'pending_auto'",
                    params![ticket.session, ticket.review_id],
                )?;
            } else {
                db.execute(
                    "UPDATE command_reviews
                     SET phase = 'rejected', reason = ?3
                     WHERE core = ?1 AND id = ?2 AND phase = 'pending_auto'",
                    params![ticket.session, ticket.review_id, MODE_CHANGED_REASON],
                )?;
            }
        }
        CommandReviewVerdict::Risk(raw) => {
            let reason = normalize_reason(DEFAULT_RISK_REASON, &raw);
            let (target_phase, target_reason) = match mode {
                TerminalMode::Confirm => ("pending_owner", reason.as_str()),
                TerminalMode::Automatic => ("rejected", reason.as_str()),
                TerminalMode::FullAccess => ("rejected", MODE_CHANGED_REASON),
            };
            db.execute(
                "UPDATE command_reviews
                 SET phase = ?3, reason = ?4
                 WHERE core = ?1 AND id = ?2 AND phase = 'pending_auto'",
                params![
                    ticket.session,
                    ticket.review_id,
                    target_phase,
                    target_reason
                ],
            )?;
        }
    }
    sp.commit()?;
    Ok(true)
}

/// Inspect undispatched command reviews for `(request, worker)`:
/// `Waiting` if any review is `pending_auto` or `pending_owner`,
/// `Approved(StagedCommand)` for the next undispatched `approved` review,
/// or `None` when no undispatched review remains.
pub(crate) fn task_review_state(
    db: &Connection,
    request: &Request,
    worker: Actor,
) -> Result<TaskReviewState> {
    let request_json = serde_json::to_string(request)?;
    let waiting: bool = db.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM command_reviews
             WHERE core = ?1 AND request = ?2 AND worker = ?3
               AND phase IN ('pending_auto', 'pending_owner')
         )",
        params![request.core, &request_json, worker],
        |r| r.get(0),
    )?;
    if waiting {
        return Ok(TaskReviewState::Waiting);
    }
    let approved = db
        .query_row(
            "SELECT id, source_turn, alias, correlation, invocation, cmd, workdir
             FROM command_reviews
             WHERE core = ?1 AND request = ?2 AND worker = ?3 AND phase = 'approved'
             ORDER BY id ASC
             LIMIT 1",
            params![request.core, &request_json, worker],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, source_turn, alias, correlation, invocation, cmd, workdir)) = approved else {
        return Ok(TaskReviewState::None);
    };
    let turn: Turn = serde_json::from_str(&source_turn)?;
    let correlation: McpCorrelation = serde_json::from_str(&correlation)?;
    let invocation: crate::terminal::Invocation = serde_json::from_str(&invocation)?;
    Ok(TaskReviewState::Approved(StagedCommand {
        id,
        session: request.core,
        worker,
        request: request.clone(),
        turn,
        selection: crate::native_terminal::Selection {
            invocation,
            alias,
            correlation,
        },
        cmd,
        workdir,
    }))
}

/// `DL.CommandReview.dispatchApproved`: one-way atomic transition from
/// `approved` to `dispatched` inside the woken Worker turn's `Issue` commit.
pub fn consume_approved(db: &Connection, core: Actor, id: u64) -> Result<bool> {
    let sp = Savepoint::begin(db)?;
    let updated = db.execute(
        "UPDATE command_reviews
         SET phase = 'dispatched', reason = NULL
         WHERE core = ?1 AND id = ?2 AND phase = 'approved'",
        params![core, id],
    )?;
    if updated == 0 {
        return Ok(false);
    }
    db.execute(
        "DELETE FROM command_review_auto_attempts WHERE core = ?1 AND review_id = ?2",
        params![core, id],
    )?;
    sp.commit()?;
    Ok(true)
}

/// `DL.CommandReview.removeWorker`: retires undispatched command reviews and
/// clears auto-review leases for `(core, worker)` while preserving
/// Session/Project `command_memory`.
pub fn remove_worker(db: &Connection, core: Actor, worker: Actor) -> Result<()> {
    let sp = Savepoint::begin(db)?;
    db.execute(
        "DELETE FROM command_review_auto_attempts
         WHERE core = ?1 AND review_id IN (
             SELECT id FROM command_reviews WHERE core = ?1 AND worker = ?2
         )",
        params![core, worker],
    )?;
    db.execute(
        "DELETE FROM command_reviews
         WHERE core = ?1 AND worker = ?2
           AND phase IN ('pending_auto', 'pending_owner', 'approved')",
        params![core, worker],
    )?;
    sp.commit()
}

/// `DL.CommandReview.recover`: clear all outstanding auto-review leases on
/// activation/recovery so interrupted `pending_auto` reviews are fenced and
/// re-evaluated cleanly.
pub fn recover_auto(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM command_review_auto_attempts", [])?;
    Ok(())
}

/// Rejected command-review receipts for `(request, worker)` in chronological
/// order, explicitly marked unexecuted (`"executed": false`, `error: true`).
pub(crate) fn rejected_receipts(
    db: &Connection,
    request: &Request,
    worker: Actor,
) -> Result<Vec<WorkerReceipt>> {
    let request_json = serde_json::to_string(request)?;
    let mut stmt = db.prepare_cached(
        "SELECT alias, correlation, invocation, COALESCE(reason, ?4)
         FROM command_reviews
         WHERE core = ?1 AND request = ?2 AND worker = ?3 AND phase = 'rejected'
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(
        params![request.core, request_json, worker, DEFAULT_RISK_REASON],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?;
    rows.map(|row| {
        let (alias, correlation, invocation, reason) = row?;
        let correlation: McpCorrelation = serde_json::from_str(&correlation)?;
        let invocation: crate::terminal::Invocation = serde_json::from_str(&invocation)?;
        Ok(WorkerReceipt {
            correlation,
            alias,
            arguments: invocation.arguments,
            result: json!({
                "status": "rejected",
                "executed": false,
                "reason": reason,
            }),
            error: true,
        })
    })
    .collect()
}

/// Strict JSON parser for `PromptKind::Review` verdicts, rejecting duplicate
/// object keys, undeclared fields, and malformed rules.
pub fn parse_verdict_json(raw: &str) -> Result<CommandReviewVerdict> {
    #[derive(Deserialize)]
    #[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
    enum VerdictWire {
        ApproveRemember {
            rule: CommandRule,
        },
        ApproveOnce {},
        Risk {
            #[serde(default)]
            reason: String,
        },
    }

    let StrictValue(value) = serde_json::from_str::<StrictValue>(raw.trim())?;
    let parsed: VerdictWire = serde_json::from_value(value)?;
    Ok(match parsed {
        VerdictWire::ApproveRemember { rule } => CommandReviewVerdict::ApproveRemember(rule),
        VerdictWire::ApproveOnce {} => CommandReviewVerdict::ApproveOnce,
        VerdictWire::Risk { reason } => CommandReviewVerdict::Risk(reason),
    })
}

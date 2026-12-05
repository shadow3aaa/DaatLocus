//! Durable UTC timer cursors. A host pulse admits occurrences, not model actions.
use crate::{Actor, Event, SessionStatus, agent_routing, kernel::Kernel};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MIN_INTERVAL_MS: u64 = 60_000;
const MAX_ID: u64 = i64::MAX as u64;
pub(crate) const POLL: Duration = Duration::from_secs(1);
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agent_timer_schedules(
 id INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, next_ms INTEGER,
 interval_ms INTEGER, content TEXT NOT NULL, paused INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS agent_timer_due ON agent_timer_schedules(next_ms,id)
 WHERE paused=0 AND next_ms IS NOT NULL;
CREATE INDEX IF NOT EXISTS agent_timer_core ON agent_timer_schedules(core,id);";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    /// UTC Unix milliseconds. A past deadline becomes eligible on the next pulse.
    pub first_at_ms: u64,
    /// Fixed interval from the scheduled occurrence, not the actual delivery time.
    pub interval_ms: Option<u64>,
    pub content: String,
}

fn validate(schedule: &Schedule) -> Result<()> {
    ensure!(
        (1..=MAX_ID).contains(&schedule.first_at_ms)
            && schedule
                .interval_ms
                .is_none_or(|ms| (MIN_INTERVAL_MS..=MAX_ID).contains(&ms))
            && (1..=4096).contains(&schedule.content.len()),
        "Invalid timer schedule"
    );
    Ok(())
}

pub(crate) fn create(db: &Connection, core: Actor, schedule: Schedule) -> Result<u64> {
    validate(&schedule)?;
    db.execute(
        "INSERT INTO agent_timer_schedules(core,next_ms,interval_ms,content) VALUES (?1,?2,?3,?4)",
        params![
            core,
            schedule.first_at_ms,
            schedule.interval_ms,
            schedule.content
        ],
    )?;
    Ok(u64::try_from(db.last_insert_rowid())?)
}

pub(crate) fn edit(
    db: &Connection,
    old_core: Actor,
    id: u64,
    core: Actor,
    schedule: Schedule,
) -> Result<bool> {
    validate(&schedule)?;
    Ok(db.execute("UPDATE agent_timer_schedules SET core=?3,next_ms=?4,interval_ms=?5,content=?6 WHERE core=?1 AND id=?2 AND next_ms IS NOT NULL", params![old_core,id,core,schedule.first_at_ms,schedule.interval_ms,schedule.content])? == 1)
}

/// A schedule that can still fire. Paused schedules belong to archived Sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledTimer {
    pub id: u64,
    pub next_at_ms: u64,
    pub interval_ms: Option<u64>,
    pub content: String,
    #[serde(default)]
    pub paused: bool,
}

pub(crate) fn list(db: &Connection, core: Actor) -> Result<Vec<ScheduledTimer>> {
    let mut stmt = db.prepare_cached(
        "SELECT id,next_ms,interval_ms,content, manual_pause FROM agent_timer_schedules
         WHERE core=?1 AND next_ms IS NOT NULL ORDER BY next_ms,id LIMIT 64",
    )?;
    stmt.query_map([core], |r| {
        Ok(ScheduledTimer {
            id: r.get(0)?,
            next_at_ms: r.get(1)?,
            interval_ms: r.get(2)?,
            content: r.get(3)?,
            paused: r.get(4)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()
    .map_err(Into::into)
}

/// A schedule of any Session, and whether the agent created it
/// (DL.AgentNativeTimer) rather than the owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimerEntry {
    pub core: Actor,
    pub timer: ScheduledTimer,
    pub by_agent: bool,
}

pub(crate) fn list_all(db: &Connection) -> Result<Vec<TimerEntry>> {
    let mut stmt = db.prepare_cached(
        "SELECT s.core,s.id,s.next_ms,s.interval_ms,s.content,
         EXISTS(SELECT 1 FROM native_timer_calls n WHERE n.schedule=s.id),s.manual_pause
         FROM agent_timer_schedules s WHERE s.next_ms IS NOT NULL ORDER BY s.next_ms,s.id LIMIT 512",
    )?;
    stmt.query_map([], |r| {
        Ok(TimerEntry {
            core: r.get(0)?,
            timer: ScheduledTimer {
                id: r.get(1)?,
                next_at_ms: r.get(2)?,
                interval_ms: r.get(3)?,
                content: r.get(4)?,
                paused: r.get(6)?,
            },
            by_agent: r.get(5)?,
        })
    })?
    .collect::<rusqlite::Result<_>>()
    .map_err(Into::into)
}

pub(crate) fn ensure_manual_pause(db: &Connection) -> Result<()> {
    let has: bool = db.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info('agent_timer_schedules') WHERE name='manual_pause')", [], |row| row.get(0))?;
    if !has {
        db.execute_batch(
            "ALTER TABLE agent_timer_schedules ADD COLUMN manual_pause INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    Ok(())
}

pub(crate) fn set_manual_pause(
    db: &Connection,
    core: Actor,
    id: u64,
    paused: bool,
) -> Result<bool> {
    Ok(db.execute("UPDATE agent_timer_schedules SET manual_pause=?3 WHERE core=?1 AND id=?2 AND next_ms IS NOT NULL", params![core,id,paused])? == 1)
}

pub(crate) fn cancel(db: &Connection, core: Actor, id: u64) -> Result<bool> {
    if !(1..=MAX_ID).contains(&id) {
        return Ok(false);
    }
    Ok(db.execute("UPDATE agent_timer_schedules SET next_ms=NULL WHERE core=?1 AND id=?2 AND next_ms IS NOT NULL", params![core,id])? != 0)
}

/// Archive/restore and cursor eligibility share the Actor fact transaction.
pub(crate) fn stage_session(db: &Connection, event: &Event) -> Result<()> {
    let (core, paused) = match event {
        Event::ArchiveSession(core) => (*core, true),
        Event::RestoreSession(core) => (*core, false),
        _ => return Ok(()),
    };
    db.execute(
        "UPDATE agent_timer_schedules SET paused=?2 WHERE core=?1 AND next_ms IS NOT NULL",
        params![core, paused],
    )?;
    Ok(())
}

pub(crate) fn utc_ms() -> Result<u64> {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    u64::try_from(ms)
        .ok()
        .filter(|&n| n <= MAX_ID)
        .context("UTC clock outside the timer range")
}

pub(crate) fn due(db: &Connection, now: u64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_timer_schedules WHERE paused=0 AND manual_pause=0 AND next_ms<=?1)",
        [now],
        |row| row.get(0),
    )?)
}

fn following(at: u64, interval: Option<u64>) -> Option<u64> {
    interval
        .filter(|&ms| ms != 0)
        .and_then(|ms| at.checked_add(ms))
        .filter(|&ms| ms <= MAX_ID)
}

/// One sampled head per schedule. No Provider, delivery, or callback is run here.
pub(crate) fn commit(db: &Connection, kernel: &Kernel, now: u64) -> Result<bool> {
    let heads = {
        let mut query = db.prepare_cached(
            "SELECT id,core,next_ms,interval_ms,content FROM agent_timer_schedules
            WHERE paused=0 AND manual_pause=0 AND next_ms<=?1 ORDER BY next_ms,id LIMIT 32",
        )?;
        query
            .query_map([now], |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, Actor>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, Option<u64>>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, core, at, interval, content) in &heads {
        ensure!(
            kernel
                .session_records
                .get(core)
                .is_some_and(|session| session.status == SessionStatus::Active),
            "Timer eligibility does not match the active Session"
        );
        agent_routing::stage_timer(db, kernel, *core, *id, *at, content)?;
        ensure!(db.execute("UPDATE agent_timer_schedules SET next_ms=?3 WHERE id=?1 AND next_ms=?2 AND paused=0 AND manual_pause=0",
            params![id,at,following(*at,*interval)])? == 1, "Timer cursor changed before commit");
    }
    Ok(!heads.is_empty())
}

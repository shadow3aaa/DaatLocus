//! DL.AgentNativeTimer: the main agent schedules a message to its own session.
use crate::{Actor, Request, agent_tool::McpCorrelation, mcp::WorkerReceipt};
use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

/// DL.AgentNativeTimer.alias
pub(crate) const ALIAS: &str = "dl_schedule_message";
/// DL.AgentNativeTimer.msPerMinute
const MS_PER_MINUTE: u64 = 60_000;
/// DL.AgentNativeTimer.maxPerRequest
pub(crate) const MAX_PER_REQUEST: usize = 4;
/// DL.AgentNativeTimer.maxSchedulesPerSession
pub(crate) const MAX_SCHEDULES: usize = 32;
/// DL.AgentTimer.maxContentBytes
pub(crate) const MAX_TEXT: usize = 4096;
const MAX_ID: u64 = i64::MAX as u64;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS native_timer_calls(
 core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL, seq INTEGER NOT NULL,
 schedule INTEGER NOT NULL, arguments TEXT NOT NULL, correlation TEXT NOT NULL,
 PRIMARY KEY(core,request,seq)) WITHOUT ROWID;";

/// DL.AgentNativeTimer.Args
#[derive(Debug, Clone)]
pub(crate) struct Args {
    pub after_minutes: u64,
    pub every_minutes: Option<u64>,
    pub text: String,
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub args: Args,
    pub correlation: McpCorrelation,
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["after_minutes","text"],"properties":{
        "after_minutes":{"type":"integer","minimum":1,"maximum":MAX_ID / MS_PER_MINUTE},
        "every_minutes":{"type":"integer","minimum":1,"maximum":MAX_ID / MS_PER_MINUTE},
        "text":{"type":"string","minLength":1,"maxLength":MAX_TEXT}}})
}

pub(crate) fn parse(args: &Value) -> Result<Args> {
    let object = args.as_object().context("Expected an object")?;
    anyhow::ensure!(
        object
            .keys()
            .all(|k| matches!(k.as_str(), "after_minutes" | "every_minutes" | "text")),
        "Unknown schedule field"
    );
    Ok(Args {
        after_minutes: args["after_minutes"]
            .as_u64()
            .context("Expected after_minutes")?,
        every_minutes: match &args["every_minutes"] {
            Value::Null => None,
            v => Some(v.as_u64().context("Expected every_minutes")?),
        },
        text: args["text"].as_str().context("Expected text")?.into(),
    })
}

fn first_at(now: u64, a: &Args) -> Option<u64> {
    now.checked_add(a.after_minutes.checked_mul(MS_PER_MINUTE)?)
}

/// DL.AgentNativeTimer.admits
pub(crate) fn admits(now: u64, a: &Args) -> bool {
    a.after_minutes >= 1
        && first_at(now, a).is_some_and(|at| at <= MAX_ID)
        && a.every_minutes
            .is_none_or(|m| m >= 1 && m.checked_mul(MS_PER_MINUTE).is_some_and(|ms| ms <= MAX_ID))
        && !a.text.is_empty()
        && a.text.len() <= MAX_TEXT
}

pub(crate) fn used(db: &Connection, r: &Request) -> Result<usize> {
    Ok(db.query_row(
        "SELECT count(*) FROM native_timer_calls WHERE core=?1 AND request=?2",
        params![r.core as i64, serde_json::to_string(r)?],
        |row| row.get(0),
    )?)
}

pub(crate) fn existing(db: &Connection, core: Actor) -> Result<usize> {
    Ok(db.query_row(
        "SELECT count(*) FROM agent_timer_schedules WHERE core=?1 AND next_ms IS NOT NULL",
        [core as i64],
        |row| row.get(0),
    )?)
}

/// DL.AgentNativeTimer.commit: the schedule and the call row in one
/// transaction (the caller's).
pub(crate) fn stage(
    db: &Connection,
    r: &Request,
    worker: Actor,
    now: u64,
    selection: &Selection,
) -> Result<u64> {
    let a = &selection.args;
    let first = first_at(now, a).context("Invalid schedule time")?;
    let id = crate::timer::create(
        db,
        r.core,
        crate::timer::Schedule {
            first_at_ms: first,
            interval_ms: a.every_minutes.map(|m| m * MS_PER_MINUTE),
            content: a.text.clone(),
        },
    )?;
    let seq = used(db, r)?;
    db.execute(
        "INSERT INTO native_timer_calls VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            r.core as i64,
            serde_json::to_string(r)?,
            worker as i64,
            seq as i64,
            id as i64,
            json!({"after_minutes":a.after_minutes,"every_minutes":a.every_minutes,"text":a.text})
                .to_string(),
            serde_json::to_string(&selection.correlation)?,
        ],
    )?;
    Ok(id)
}

pub(crate) fn receipts(db: &Connection, r: &Request, worker: Actor) -> Result<Vec<WorkerReceipt>> {
    let mut query = db.prepare_cached(
        "SELECT schedule,arguments,correlation FROM native_timer_calls
        WHERE core=?1 AND request=?2 AND worker=?3 ORDER BY seq LIMIT ?4",
    )?;
    let rows = query.query_map(
        params![
            r.core as i64,
            serde_json::to_string(r)?,
            worker as i64,
            MAX_PER_REQUEST
        ],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (id, arguments, correlation) = row?;
        out.push(WorkerReceipt {
            correlation: serde_json::from_str(&correlation)?,
            alias: ALIAS.into(),
            arguments: serde_json::from_str(&arguments)?,
            result: json!({"scheduled": id}),
            error: false,
        });
    }
    Ok(out)
}

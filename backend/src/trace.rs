//! DL.AgentTrace: per-request step history for the conversation timeline.
//! Advisory only: written beside the kernel and never read by scheduling,
//! recovery or authority checks. Tool results stay in the ledgers that own
//! them and are joined by Provider call ID when read.
use crate::{Actor, Request, store::Store};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::mpsc;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agent_trace(
 core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL, seq INTEGER NOT NULL,
 thinking TEXT NOT NULL, started_ms INTEGER NOT NULL, ended_ms INTEGER NOT NULL, call TEXT,
 PRIMARY KEY(core,request,seq)) WITHOUT ROWID;";

/// DL.AgentTrace.maxThinkingBytes
const MAX_THINKING: usize = 262144;
/// DL.AgentTrace.maxArgumentBytes
const MAX_ARGUMENTS: usize = 65536;
/// DL.AgentTrace.maxRows
const MAX_ROWS: usize = 64;

/// DL.AgentTrace.Call
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Call {
    pub alias: String,
    pub call_id: String,
    pub arguments: String,
}

/// One provider turn, sent by the model thread before its answer.
pub(crate) struct Turn {
    pub request: Request,
    pub worker: Actor,
    pub generation: u64,
    pub thinking: String,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub call: Option<Call>,
}

/// Where a model thread reports its turn.
#[derive(Clone)]
pub(crate) struct Target {
    pub tx: mpsc::Sender<Turn>,
    pub request: Request,
    pub worker: Actor,
    pub generation: u64,
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// DL.AgentTrace.record. `current` is the same fence as the producing turn:
/// the current generation and a live task owned by `worker`.
pub(crate) fn record(s: &Store, turn: Turn) -> Result<()> {
    let current = s.foreground
        && s.generation == turn.generation
        && s.kernel
            .jobs
            .get(&turn.request)
            .is_some_and(|j| j.actor == turn.worker && j.phase.live());
    let admitted = current
        && turn.thinking.len() <= MAX_THINKING
        && turn.started_ms <= turn.ended_ms
        && turn
            .call
            .as_ref()
            .is_none_or(|c| c.arguments.len() <= MAX_ARGUMENTS);
    if !admitted {
        return Ok(());
    }
    let db = s.mcp_db();
    let request = serde_json::to_string(&turn.request)?;
    let tx = db.unchecked_transaction()?;
    let seq: usize = tx.query_row(
        "SELECT count(*) FROM agent_trace WHERE core=?1 AND request=?2",
        params![turn.request.core as i64, request],
        |r| r.get(0),
    )?;
    if seq >= MAX_ROWS {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO agent_trace VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            turn.request.core as i64,
            request,
            turn.worker as i64,
            seq as i64,
            turn.thinking,
            turn.started_ms as i64,
            turn.ended_ms as i64,
            turn.call.map(|c| serde_json::to_string(&c)).transpose()?,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// One step of a request's timeline.
#[derive(Clone, Debug, PartialEq)]
pub struct TraceStep {
    pub thinking: String,
    pub thinking_ms: u64,
    pub call: Option<TraceCall>,
}

/// A native call and, once settled, its result.
#[derive(Clone, Debug, PartialEq)]
pub struct TraceCall {
    /// The tool or shell command's rendering identity.
    pub alias: String,
    /// The MCP tool name for `dl_mcp_*` calls.
    pub tool: Option<String>,
    pub arguments: Value,
    pub result: Option<Value>,
    pub error: bool,
    /// Time from the call to the next step, when there is one.
    pub duration_ms: Option<u64>,
    /// Recorded invocation stages, ordered by their dispatch within this Bash call.
    pub stages: Vec<TraceCall>,
}

pub(crate) fn steps(s: &Store, request: &Request) -> Result<Vec<TraceStep>> {
    let db = s.mcp_db();
    let mut query = db.prepare_cached(
        "SELECT worker,thinking,started_ms,ended_ms,call FROM agent_trace
        WHERE core=?1 AND request=?2 ORDER BY seq LIMIT ?3",
    )?;
    let rows = query
        .query_map(
            params![
                request.core as i64,
                serde_json::to_string(request)?,
                MAX_ROWS
            ],
            |r| {
                Ok((
                    r.get::<_, i64>(0)? as Actor,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)? as u64,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let Some(worker) = rows.first().map(|r| r.0) else {
        return Ok(Vec::new());
    };
    let receipts = receipts(s, request, worker)?;
    let mut steps = Vec::with_capacity(rows.len());
    for (index, (_, thinking, started, ended, call)) in rows.iter().enumerate() {
        let call = call
            .as_deref()
            .map(serde_json::from_str::<Call>)
            .transpose()?
            .map(|c| {
                let receipt = receipts.iter().find(|r| r.correlation.call_id == c.call_id);
                let tool = c
                    .alias
                    .strip_prefix("dl_mcp_")
                    .and_then(|_| mcp_tool(s, request, &c.call_id));
                TraceCall {
                    arguments: serde_json::from_str(&c.arguments)
                        .unwrap_or(Value::String(c.arguments.clone())),
                    result: receipt.map(|r| r.result.clone()),
                    error: receipt.is_some_and(|r| r.error),
                    duration_ms: rows
                        .get(index + 1)
                        .map(|next| next.2.saturating_sub(*ended)),
                    tool,
                    alias: c.alias,
                    stages: Vec::new(),
                }
            });
        let mut call = call;
        if let Some(call) = call.as_mut().filter(|call| call.alias == "bash")
            && let Some(encoded) = call_id_at(&rows[index].4)?
        {
            call.stages = stages(db, request, worker, &encoded)?;
        }
        steps.push(TraceStep {
            thinking: thinking.clone(),
            thinking_ms: ended.saturating_sub(*started),
            call,
        });
    }
    Ok(steps)
}

fn call_id_at(encoded: &Option<String>) -> Result<Option<String>> {
    Ok(encoded
        .as_deref()
        .map(serde_json::from_str::<Call>)
        .transpose()?
        .map(|call| call.call_id))
}

fn stages(
    db: &rusqlite::Connection,
    r: &Request,
    worker: Actor,
    parent: &str,
) -> Result<Vec<TraceCall>> {
    let mut q = db.prepare_cached("SELECT alias,tool,arguments,result,error,pipe_in,pipe_out FROM bash_tool_stages WHERE (core,request,worker,parent)=(?1,?2,?3,?4) ORDER BY position")?;
    let rows = q.query_map(
        params![r.core, serde_json::to_string(r)?, worker, parent],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        },
    )?;
    let mut stages = rows
        .map(|row| {
            let (alias, tool, arguments, result, error, input, output) = row?;
            Ok((
                TraceCall {
                    alias,
                    tool,
                    arguments: serde_json::from_str(&arguments)?,
                    result: result.as_deref().map(serde_json::from_str).transpose()?,
                    error,
                    duration_ms: None,
                    stages: Vec::new(),
                },
                input,
                output,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut ordered = Vec::with_capacity(stages.len());
    while !stages.is_empty() {
        // Prefer observed dispatch order unless the OS identifies an upstream
        // stage. Ignore ambiguous matches instead of guessing from command text.
        let next = stages
            .iter()
            .enumerate()
            .position(|(right, (_, input, _))| {
                input.as_ref().is_none_or(|pipe| {
                    stages
                        .iter()
                        .enumerate()
                        .filter(|(left, (_, _, out))| *left != right && out.as_ref() == Some(pipe))
                        .take(2)
                        .count()
                        != 1
                })
            })
            .unwrap_or(0);
        ordered.push(stages.remove(next).0);
    }
    Ok(ordered)
}

fn mcp_tool(s: &Store, request: &Request, call_id: &str) -> Option<String> {
    s.mcp_db()
        .query_row(
            "SELECT c.name FROM mcp_stdio_worker_bindings b JOIN mcp_stdio_calls c ON c.id=b.id
            WHERE b.core=?1 AND b.request=?2 AND json_extract(b.correlation,'$.call_id')=?3",
            params![
                request.core as i64,
                serde_json::to_string(request).ok()?,
                call_id
            ],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
}

/// Settled native results for this request, from the ledgers that own them.
fn receipts(s: &Store, r: &Request, worker: Actor) -> Result<Vec<crate::mcp::WorkerReceipt>> {
    let db = s.mcp_db();
    let mut all = Vec::new();
    if let crate::mcp::WorkerHistory::Ready(history) = crate::mcp::worker_history(s, r, worker)? {
        all.extend(history);
    }
    all.extend(crate::github::read::history(db, r, worker)?.unwrap_or_default());
    all.extend(crate::github::login::receipt(db, r, worker)?);
    all.extend(crate::github::write::receipts(db, r, worker)?);
    all.extend(crate::native_note::receipt(db, r, worker)?);
    all.extend(crate::native_timer::receipts(db, r, worker)?);
    all.extend(
        crate::native_delegate::receipts(db, &s.kernel, r, worker)?
            .into_iter()
            .map(|(_, receipt)| receipt),
    );
    all.extend(crate::team::receipt(db, r, worker)?);
    all.extend(crate::native_read::receipts(db, &s.kernel, r, worker)?);
    all.extend(crate::native_permission::receipt(db, r, worker)?.map(|(_, receipt)| receipt));
    for call in crate::runner::terminal_calls(&s.kernel, r) {
        let Some(outcome) = s.kernel.confirmed.get(call) else {
            continue;
        };
        let turn = crate::kernel::Turn {
            actor: worker,
            slot: 0,
            epoch: 0,
        };
        all.extend(crate::native_terminal::receipt(db, call, turn, outcome)?);
    }
    Ok(all)
}

use crate::{
    Outcome, Request,
    agent_tool::McpCorrelation,
    kernel::{Call, Turn},
    mcp::WorkerReceipt,
    terminal,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_terminal_calls(
 invocation TEXT PRIMARY KEY, core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL,
 generation INTEGER NOT NULL, source TEXT NOT NULL, alias TEXT NOT NULL, correlation TEXT NOT NULL,
 UNIQUE(core,request,worker,correlation)) WITHOUT ROWID;";

#[derive(Debug)]
pub(crate) struct Selection {
    pub invocation: terminal::Invocation,
    pub alias: String,
    pub correlation: McpCorrelation,
}

pub(crate) fn used(
    db: &Connection,
    request: &Request,
    turn: Turn,
    correlation: &McpCorrelation,
) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM native_terminal_calls WHERE (core,request,worker,correlation)=(?1,?2,?3,?4))",
        params![request.core,serde_json::to_string(request)?,turn.actor,serde_json::to_string(correlation)?], |r| r.get(0))?)
}

pub(crate) fn bind(
    db: &Connection,
    call: &Call,
    generation: u64,
    turn: Turn,
    selection: &Selection,
) -> Result<()> {
    db.execute(
        "INSERT INTO native_terminal_calls VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            serde_json::to_string(call)?,
            call.request.core,
            serde_json::to_string(&call.request)?,
            turn.actor,
            generation,
            serde_json::to_string(&turn)?,
            selection.alias,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    Ok(())
}

pub(crate) fn current(db: &Connection, call: &Call, generation: u64, turn: Turn) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_terminal_calls WHERE
        (invocation,core,request,worker,generation,source)=(?1,?2,?3,?4,?5,?6))",
        params![
            serde_json::to_string(call)?,
            call.request.core,
            serde_json::to_string(&call.request)?,
            turn.actor,
            generation,
            serde_json::to_string(&turn)?
        ],
        |r| r.get(0),
    )?)
}

pub(crate) fn receipt(
    db: &Connection,
    call: &Call,
    turn: Turn,
    outcome: Option<&Outcome>,
) -> Result<Option<WorkerReceipt>> {
    let row = db.query_row("SELECT n.alias,n.correlation FROM native_terminal_calls n LEFT JOIN terminal_receipts r USING(invocation)
        WHERE (n.invocation,n.core,n.request,n.worker)=(?1,?2,?3,?4) AND (?5 OR r.invocation IS NOT NULL)",
        params![serde_json::to_string(call)?,call.request.core,serde_json::to_string(&call.request)?,turn.actor,outcome.is_none()],
        |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
    row.map(|(alias, correlation)| {
        let invocation: terminal::Invocation = serde_json::from_str(&call.action)?;
        let correlation: McpCorrelation = serde_json::from_str(&correlation)?;
        let mut result = match outcome {
            Some(outcome) => serde_json::to_value(outcome)?,
            None => serde_json::json!({"status":"unknown", "replayed":false, "message":"The terminal outcome could not be verified after interruption. Do not retry this operation; continue only with work that does not depend on it."}),
        };
        if alias == "bash" && outcome.is_some() {
            let mut q = db.prepare_cached("SELECT d.id,d.status FROM bash_tool_stages b JOIN github_write_drafts d
                ON (d.id,d.core,d.request,d.worker)=(json_extract(b.result,'$.draft'),b.core,b.request,b.worker)
                WHERE (b.core,b.request,b.worker,b.parent,b.alias)=(?1,?2,?3,?4,?5) ORDER BY b.position")?;
            let states = q.query_map(params![call.request.core, serde_json::to_string(&call.request)?, turn.actor,
                correlation.call_id, crate::github::write::ALIAS], |row| {
                    Ok(serde_json::json!({"draft":row.get::<_, u64>(0)?,"state":row.get::<_, String>(1)?}))
                })?.collect::<rusqlite::Result<Vec<_>>>()?;
            if !states.is_empty() {
                result["github_drafts"] = serde_json::Value::Array(states);
            }
        }
        Ok(WorkerReceipt {
            alias,
            correlation,
            arguments: invocation.arguments,
            result,
            error: matches!(outcome, Some(Outcome::Failure(_))),
        })
    })
    .transpose()
}

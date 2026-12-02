use crate::{
    Actor, Body, Outcome, Request, agent_tool::McpCorrelation, kernel::Call, mcp::WorkerReceipt,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

pub(crate) const ALIAS: &str = "dl_save_note";
pub(crate) const MAX_TEXT: usize = 8192;
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_note_calls(
 core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL,
 invocation TEXT NOT NULL UNIQUE REFERENCES notes(invocation), correlation TEXT NOT NULL,
 PRIMARY KEY(core,request)) WITHOUT ROWID;";

#[derive(Debug)]
pub(crate) struct Selection {
    pub text: String,
    pub correlation: McpCorrelation,
}

pub(crate) fn stage(
    db: &Connection,
    call: &Call,
    worker: Actor,
    selection: &Selection,
    saved: &Outcome,
) -> Result<()> {
    ensure!(
        (1..=MAX_TEXT).contains(&selection.text.len()),
        "Invalid note text length"
    );
    let invocation = serde_json::to_string(call)?;
    db.execute(
        "INSERT INTO notes(invocation,content,receipt) VALUES (?1,?2,?3)",
        params![invocation, call.action, serde_json::to_string(saved)?],
    )?;
    db.execute(
        "INSERT INTO native_note_calls VALUES (?1,?2,?3,?4,?5)",
        params![
            call.request.core,
            serde_json::to_string(&call.request)?,
            worker,
            invocation,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    Ok(())
}

pub(crate) fn receipt(
    db: &Connection,
    request: &Request,
    worker: Actor,
) -> Result<Option<WorkerReceipt>> {
    let row = db.query_row("SELECT n.content,n.receipt,c.correlation FROM native_note_calls c JOIN notes n ON n.invocation=c.invocation
        WHERE (c.core,c.request,c.worker)=(?1,?2,?3)",
        params![request.core,serde_json::to_string(request)?,worker], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,r.get::<_,String>(2)?))).optional()?;
    row.map(|(text, result, correlation)| {
        let outcome: Outcome = serde_json::from_str(&result)?;
        let Outcome::Success(Body { text: message, .. }) = outcome else {
            anyhow::bail!("Invalid native note receipt");
        };
        Ok(WorkerReceipt {
            correlation: serde_json::from_str(&correlation)?,
            alias: ALIAS.into(),
            arguments: json!({"text":text}),
            result: json!({"message":message}),
            error: false,
        })
    })
    .transpose()
}

//! Durable submission receipts, distinct from approval and execution.
use crate::{
    Actor, Outcome, PermissionResource, PermissionScope, Request,
    agent_tool::{McpCorrelation, PermissionInput},
    mcp::WorkerReceipt,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

pub(crate) const ALIAS: &str = "dl_request_permission";
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_permission_calls(
 core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL,
 application INTEGER NOT NULL UNIQUE REFERENCES worker_permission_reviews(id),
 arguments TEXT NOT NULL, correlation TEXT NOT NULL,
 PRIMARY KEY(core,request,worker)) WITHOUT ROWID;
 CREATE INDEX IF NOT EXISTS native_permission_owner ON native_permission_calls(core,worker);";

#[derive(Debug)]
pub(crate) struct Selection {
    pub input: PermissionInput,
    pub correlation: McpCorrelation,
}

impl Selection {
    pub(crate) fn scope(&self) -> Option<PermissionScope> {
        use crate::PermissionOperation::*;
        let i = &self.input;
        let resource = match (i.operation, i.session_id.as_ref()) {
            (SaveNote, None) if i.path == "notes" => PermissionResource::Notes,
            (RunReadOnly | RunWritable, None) => PermissionResource::Workspace(i.path.clone()),
            (Poll | Input, Some(id)) => PermissionResource::Process {
                workspace: i.path.clone(),
                session_id: id.clone(),
            },
            _ => return None,
        };
        Some(PermissionScope {
            resource,
            operation: i.operation,
        })
    }
}

/// Both inserts are private to the caller's transaction until commit.
pub(crate) fn stage(
    db: &Connection,
    r: &Request,
    w: Actor,
    scope: &PermissionScope,
    selection: &Selection,
) -> Result<bool> {
    let key = serde_json::to_string(r)?;
    if db.query_row("SELECT EXISTS(SELECT 1 FROM native_permission_calls WHERE (core,request,worker)=(?1,?2,?3))",
        params![r.core as i64,key,w as i64], |row| row.get::<_,bool>(0))? {
        return Ok(false);
    }
    let application = crate::permission::submit(db, r.core, w, scope, &selection.input.reason)?;
    db.execute(
        "INSERT INTO native_permission_calls VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            r.core as i64,
            key,
            w as i64,
            application,
            serde_json::to_string(&selection.input)?,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    Ok(true)
}

pub(crate) fn receipt(
    db: &Connection,
    r: &Request,
    w: Actor,
) -> Result<Option<(u64, WorkerReceipt)>> {
    let row = db
        .query_row(
            "SELECT p.application,p.arguments,p.correlation FROM native_permission_calls p
        JOIN worker_permission_reviews a ON (a.id,a.core,a.worker)=(p.application,p.core,p.worker)
        WHERE (p.core,p.request,p.worker)=(?1,?2,?3)",
            params![r.core as i64, serde_json::to_string(r)?, w as i64],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(id, args, correlation)| {
        Ok((
            id,
            WorkerReceipt {
                alias: ALIAS.into(),
                arguments: serde_json::from_str(&args)?,
                correlation: serde_json::from_str(&correlation)?,
                result: json!({"application_id":id,"status":"submitted","execution":"not_run"}),
                error: false,
            },
        ))
    })
    .transpose()
}

pub(crate) fn finish(id: u64) -> Outcome {
    Outcome::Failure(format!(
        "Permission request #{id} was submitted for review. No tool was run."
    ))
}

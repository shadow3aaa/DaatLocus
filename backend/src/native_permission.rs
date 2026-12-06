//! Durable submission receipts, distinct from approval and execution.
use crate::{
    Actor, PermissionResource, PermissionScope, Request,
    agent_tool::{McpCorrelation, PermissionInput},
    mcp::WorkerReceipt,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

pub(crate) const ALIAS: &str = "request_write_access";
pub(crate) const WAIT_REASON: &str = "permission-review";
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
        let i = &self.input;
        let resource = match i.session_id.as_ref() {
            None if !i.path.is_empty() => PermissionResource::Path(i.path.clone()),
            _ => return None,
        };
        Some(PermissionScope { resource })
    }
}

pub(crate) fn exists(db: &Connection, r: &Request, w: Actor) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM native_permission_calls WHERE (core,request,worker)=(?1,?2,?3))",
        params![r.core,serde_json::to_string(r)?,w], |row| row.get(0))?)
}

/// Both inserts are private to the caller's transaction until commit.
pub(crate) fn stage(
    db: &Connection,
    r: &Request,
    w: Actor,
    scope: &PermissionScope,
    selection: &Selection,
) -> Result<()> {
    let application = crate::permission::submit(db, r.core, w, scope, &selection.input.reason)?;
    db.execute(
        "INSERT INTO native_permission_calls VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            r.core as i64,
            serde_json::to_string(r)?,
            w as i64,
            application,
            serde_json::to_string(&selection.input)?,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    Ok(())
}

pub(crate) fn reviewed(db: &Connection, r: &Request, w: Actor) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_permission_calls p
        JOIN worker_permission_reviews a ON (a.id,a.core,a.worker)=(p.application,p.core,p.worker)
        WHERE (p.core,p.request,p.worker)=(?1,?2,?3) AND a.approved IS NOT NULL)",
        params![r.core, serde_json::to_string(r)?, w],
        |row| row.get(0),
    )?)
}

pub(crate) fn receipt(
    db: &Connection,
    r: &Request,
    w: Actor,
) -> Result<Option<(Option<bool>, WorkerReceipt)>> {
    let row = db
        .query_row(
            "SELECT p.application,p.arguments,p.correlation,a.approved FROM native_permission_calls p
        JOIN worker_permission_reviews a ON (a.id,a.core,a.worker)=(p.application,p.core,p.worker)
        WHERE (p.core,p.request,p.worker)=(?1,?2,?3)",
            params![r.core as i64, serde_json::to_string(r)?, w as i64],
            |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<bool>>(3)?,
                ))
            },
        )
        .optional()?;
    row.map(|(id, args, correlation, approved)| {
        Ok((
            approved,
            WorkerReceipt {
                alias: ALIAS.into(),
                arguments: serde_json::from_str(&args)?,
                correlation: serde_json::from_str(&correlation)?,
                result: json!({"application_id":id,"status":match approved {None => "pending", Some(true) => "approved", Some(false) => "denied"},"execution":"not_run"}),
                error: approved == Some(false),
            },
        ))
    })
    .transpose()
}

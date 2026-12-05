//! A signed-out tool call settles locally; it never enters a GitHub adapter.
use super::{Github, live};
use crate::{
    Actor, ExecutionController, Request, agent_tool::McpCorrelation, kernel::Turn,
    mcp::WorkerReceipt, store::Store,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS github_login_receipts(
    core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL,
    alias TEXT NOT NULL, correlation TEXT NOT NULL,
    PRIMARY KEY(core,request,worker)) WITHOUT ROWID;";
const CODE: &str = "github_login_required";
pub(crate) const MESSAGE: &str = "Ask the user to sign in to GitHub in Settings → User → Connections, then ask them to retry. No GitHub operation was performed.";

#[derive(Debug)]
pub(crate) enum Tool {
    Read,
    ApiRead,
    Search,
    Draft,
}

impl Tool {
    pub(crate) const ALL: [Self; 4] = [Self::Read, Self::ApiRead, Self::Search, Self::Draft];

    pub(crate) fn alias(&self) -> &'static str {
        match self {
            Self::Read => super::read::TOOL,
            Self::ApiRead => super::api::READ,
            Self::Search => super::search::ALIAS,
            Self::Draft => super::write::ALIAS,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub tool: Tool,
    pub correlation: McpCorrelation,
}

impl Github {
    pub(crate) fn login_required(&self, s: &Store, core: Actor) -> bool {
        matches!(s.execution_controller(), ExecutionController::Local(_))
            && !self.has_bound_repository(core)
    }

    pub(crate) fn login_offer(&self, s: &Store, r: &Request, turn: Turn) -> Result<bool> {
        if !self.login_required(s, r.core)
            || !live(s, r.core)
            || !s.kernel.owns(r, turn)
            || !crate::team::live(&s.kernel, r, turn.actor)
            || !crate::runner::terminal_lineage(&s.kernel, r)
            || s.idle_task_source(r)?.is_some()
        {
            return Ok(false);
        }
        Ok(!s.mcp_db().query_row(
            "SELECT EXISTS(SELECT 1 FROM github_login_receipts WHERE (core,request,worker)=(?1,?2,?3))",
            params![r.core, serde_json::to_string(r)?, turn.actor],
            |row| row.get::<_, bool>(0),
        )?)
    }

    pub(crate) fn record_login_required(
        &self,
        s: &Store,
        r: &Request,
        turn: Turn,
        generation: u64,
        selection: &Selection,
    ) -> Result<bool> {
        if generation != s.generation || !self.login_offer(s, r, turn)? {
            return Ok(false);
        }
        Ok(s.mcp_db().execute(
            "INSERT INTO github_login_receipts VALUES (?1,?2,?3,?4,?5) ON CONFLICT DO NOTHING",
            params![
                r.core,
                serde_json::to_string(r)?,
                turn.actor,
                selection.tool.alias(),
                serde_json::to_string(&selection.correlation)?
            ],
        )? == 1)
    }
}

pub(crate) fn receipt(
    db: &Connection,
    r: &Request,
    worker: Actor,
) -> Result<Option<WorkerReceipt>> {
    let row = db.query_row(
        "SELECT alias,correlation FROM github_login_receipts WHERE (core,request,worker)=(?1,?2,?3)",
        params![r.core, serde_json::to_string(r)?, worker],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    row.map(|(alias, correlation)| {
        Ok(WorkerReceipt {
            alias,
            correlation: serde_json::from_str(&correlation)?,
            arguments: json!({}),
            result: json!({"code": CODE, "message": MESSAGE}),
            error: true,
        })
    })
    .transpose()
}

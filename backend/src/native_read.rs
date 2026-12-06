//! One-hop observation of immutable Thread messages by their stable IDs.
use crate::{
    Actor, Request, ThreadLink, ThreadMessageId, ThreadObject, ThreadPrincipal,
    agent_tool::McpCorrelation, kernel::Kernel, mcp::WorkerReceipt, threads,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

pub(crate) const ALIAS: &str = "read_thread_message";
const LIMIT: usize = 8;
const MAX_TEXT_BYTES: usize = 8192;
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_thread_reads(
 core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL,
 ordinal INTEGER NOT NULL, correlation TEXT NOT NULL, message INTEGER NOT NULL, readable INTEGER NOT NULL,
 PRIMARY KEY(core,request,worker,ordinal), UNIQUE(core,request,worker,correlation)) WITHOUT ROWID;";

#[derive(Debug)]
pub(crate) struct Selection {
    pub message: ThreadMessageId,
    pub correlation: McpCorrelation,
}

pub(crate) fn schema(ids: &[ThreadMessageId]) -> Value {
    json!({"type":"object","properties":{"message_id":{"type":"integer","enum":ids}},
           "required":["message_id"],"additionalProperties":false})
}

pub(crate) fn parse(args: &Value) -> Result<ThreadMessageId> {
    ensure!(
        args.as_object().is_some_and(|obj| obj.len() == 1),
        "Expected only message_id"
    );
    let id = args["message_id"]
        .as_u64()
        .filter(|id| valid(*id))
        .context("Invalid Thread message ID")?;
    Ok(ThreadMessageId(id))
}

fn valid(id: u64) -> bool {
    (1..=i64::MAX as u64).contains(&id)
}

/// DL.AgentNativeRead.knownLinks: only this task's typed inputs, never history,
/// root context, free text, or the contents of a tool result.
pub(crate) fn known_links(
    db: &Connection,
    kernel: &Kernel,
    r: &Request,
    who: ThreadPrincipal,
) -> Result<Vec<ThreadLink>> {
    let Some(job) = kernel.jobs.get(r) else {
        return Ok(Vec::new());
    };
    let access = threads::Access {
        kernel,
        core: r.core,
    };
    let mut out = Vec::new();
    for link in std::iter::once(&job.body)
        .chain(&job.inbox)
        .flat_map(|body| &body.thread_refs)
        .take(LIMIT)
    {
        let valid = match who {
            ThreadPrincipal::Worker(_) => matches!(link, ThreadLink::Message(id) if valid(id.0)),
            ThreadPrincipal::Router => crate::native_router_read::valid(link),
        };
        if valid
            && !out.contains(link)
            && !threads::is_channel_link(db, r.core, link)?
            && access.resolves(db, who, link)?
        {
            out.push(link.clone());
        }
    }
    Ok(out)
}

pub(crate) fn available(db: &Connection, r: &Request, w: Actor) -> Result<bool> {
    let count: usize = db.query_row(
        "SELECT count(*) FROM native_thread_reads WHERE (core,request,worker)=(?1,?2,?3)",
        params![r.core, serde_json::to_string(r)?, w],
        |row| row.get(0),
    )?;
    Ok(count < LIMIT)
}

/// The caller holds the current Worker turn and the SQLite writer transaction.
pub(crate) fn stage(
    db: &Connection,
    kernel: &Kernel,
    r: &Request,
    w: Actor,
    selection: &Selection,
) -> Result<bool> {
    ensure!(valid(selection.message.0), "Invalid Thread message ID");
    if !known_links(db, kernel, r, ThreadPrincipal::Worker(w))?
        .contains(&ThreadLink::Message(selection.message))
    {
        return Ok(false);
    }
    let count = db.execute(
        "INSERT INTO native_thread_reads
        SELECT ?1,?2,?3,count(*)+1,?4,?5,?6 FROM native_thread_reads
        WHERE (core,request,worker)=(?1,?2,?3) HAVING count(*) < ?7
        ON CONFLICT(core,request,worker,correlation) DO NOTHING",
        params![
            r.core,
            serde_json::to_string(r)?,
            w,
            serde_json::to_string(&selection.correlation)?,
            selection.message.0,
            true,
            LIMIT
        ],
    )?;
    Ok(count == 1)
}

pub(crate) fn receipts(
    db: &Connection,
    kernel: &Kernel,
    r: &Request,
    w: Actor,
) -> Result<Vec<WorkerReceipt>> {
    let access = threads::Access {
        kernel,
        core: r.core,
    };
    let mut select = db.prepare_cached(
        "SELECT correlation,message,readable FROM native_thread_reads
        WHERE (core,request,worker)=(?1,?2,?3) ORDER BY ordinal LIMIT ?4",
    )?;
    let mut rows = select.query(params![r.core, serde_json::to_string(r)?, w, LIMIT])?;
    let mut receipts = Vec::new();
    while let Some(row) = rows.next()? {
        let message = ThreadMessageId(row.get(1)?);
        let visible = if row.get::<_, bool>(2)? {
            threads::resolve_in(
                db,
                access,
                ThreadPrincipal::Worker(w),
                &ThreadLink::Message(message),
            )?
        } else {
            None
        };
        let view = if let Some(ThreadObject::Message(record)) = visible {
            let text = (record.text.len() <= MAX_TEXT_BYTES).then_some(record.text);
            Some(
                json!({"message_id":record.id,"thread_id":record.thread,"author":record.author,
                        "text":text,"links":record.links}),
            )
        } else {
            None
        };
        receipts.push(WorkerReceipt {
            correlation: serde_json::from_str(&row.get::<_, String>(0)?)?,
            alias: ALIAS.into(),
            arguments: json!({"message_id":message}),
            error: view.is_none(),
            result: json!({"message":view}),
        });
    }
    Ok(receipts)
}

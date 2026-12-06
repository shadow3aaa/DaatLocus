//! Session Router observation through the ordinary local-action outbox.
use crate::{
    Request, ThreadId, ThreadLink, ThreadMessageId,
    agent_routing::{ActionKey, Decision, LocalResult},
    agent_tool::McpCorrelation,
    mcp::WorkerReceipt,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) const ALIAS: &str = "read_link";
const MAX_DEPTH: usize = 32;
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS agent_core_native_reads(
 core INTEGER NOT NULL, batch INTEGER NOT NULL, ordinal INTEGER NOT NULL, request_key INTEGER NOT NULL, correlation TEXT NOT NULL,
 PRIMARY KEY(core,batch,ordinal), UNIQUE(core,request_key,correlation),
 FOREIGN KEY(core,batch,ordinal) REFERENCES agent_actions(core,batch,ordinal)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS agent_core_native_reads_request ON agent_core_native_reads(core,request_key,batch,ordinal);";

#[derive(Debug)]
pub(crate) struct Selection {
    pub link: ThreadLink,
    pub correlation: McpCorrelation,
}

pub(crate) fn schema() -> Value {
    fn object(field: &str, value: Value) -> Value {
        json!({"type":"object","properties":{(field):value},"required":[field],"additionalProperties":true})
    }
    let key = json!({"type":"integer","minimum":0,"maximum":i64::MAX});
    let id = json!({"type":"integer","minimum":1,"maximum":i64::MAX});
    let task = json!({"type":"object","properties":{"core":id,"key":key,
        "children":{"type":"array","maxItems":MAX_DEPTH,"items":key}},
        "required":["core","key","children"],"additionalProperties":true});
    object(
        "link",
        json!({"oneOf":[object("thread",id.clone()), object("message",id.clone()),
        object("worker",id), object("task",task)]}),
    )
}

pub(crate) fn parse(mut args: Value) -> Result<ThreadLink> {
    #[derive(Deserialize)]
    struct Args {
        link: Link,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Link {
        Thread(ThreadId),
        Message(ThreadMessageId),
        Worker(crate::Actor),
        Task(Task),
    }

    #[derive(Deserialize)]
    struct Task {
        core: crate::Actor,
        key: u64,
        children: Vec<u64>,
    }

    if let Some(link) = args.get_mut("link") {
        crate::agent_tool::retain_fields(link, &["thread", "message", "worker", "task"])?;
    }
    let link = match serde_json::from_value::<Args>(args)?.link {
        Link::Thread(id) => ThreadLink::Thread(id),
        Link::Message(id) => ThreadLink::Message(id),
        Link::Worker(w) => ThreadLink::Worker(w),
        Link::Task(Task {
            core,
            key,
            children,
        }) => ThreadLink::Task(Request {
            core,
            key,
            children,
        }),
    };
    ensure!(valid(&link), "Invalid Router reference");
    Ok(link)
}

pub(crate) fn valid(link: &ThreadLink) -> bool {
    let key = |id: u64| id <= i64::MAX as u64;
    let id = |raw| raw != 0 && key(raw);
    match link {
        ThreadLink::Thread(t) => id(t.0),
        ThreadLink::Message(m) => id(m.0),
        ThreadLink::Worker(w) => id(*w),
        ThreadLink::Task(r) => {
            id(r.core)
                && key(r.key)
                && r.children.len() <= MAX_DEPTH
                && r.children.iter().copied().all(key)
        }
    }
}

pub(crate) fn available(
    db: &Connection,
    r: &Request,
    call: Option<&McpCorrelation>,
) -> Result<bool> {
    let call = call.map(serde_json::to_string).transpose()?;
    let ready = db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM agent_core_native_reads
        WHERE (core,request_key,correlation)=(?1,?2,?3))",
        params![r.core as i64, r.key, call],
        |row| row.get::<_, bool>(0),
    )?;
    Ok(ready && crate::agent_routing::head_action(db, r.core)?.is_none())
}

/// Called only after the same writer transaction checks the current capture.
pub(crate) fn enqueue(
    db: &Connection,
    r: &Request,
    epoch: u64,
    selection: &Selection,
) -> Result<()> {
    db.execute(
        "INSERT INTO agent_actions(core,batch,ordinal,body,stage) VALUES (?1,?2,0,?3,0)",
        params![
            r.core as i64,
            epoch,
            serde_json::to_string(&Decision::Read(selection.link.clone()))?
        ],
    )?;
    db.execute(
        "INSERT INTO agent_core_native_reads VALUES (?1,?2,0,?3,?4)",
        params![
            r.core as i64,
            epoch,
            r.key,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    Ok(())
}

pub(crate) fn linked(db: &Connection, key: ActionKey) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM agent_core_native_reads WHERE (core,batch,ordinal)=(?1,?2,?3))",
        params![key.core as i64,key.batch,key.index], |r| r.get(0))?)
}

pub(crate) enum History {
    Pending,
    Ready(Vec<WorkerReceipt>),
}

pub(crate) fn history(db: &Connection, r: &Request) -> Result<History> {
    let (pending, rows) = receipts(db, r)?;
    Ok(if pending {
        History::Pending
    } else {
        History::Ready(rows)
    })
}

pub(crate) fn trace_receipts(db: &Connection, r: &Request) -> Result<Vec<WorkerReceipt>> {
    Ok(receipts(db, r)?.1)
}

fn receipts(db: &Connection, r: &Request) -> Result<(bool, Vec<WorkerReceipt>)> {
    let mut q = db.prepare_cached("SELECT n.correlation,a.stage,a.body,s.body FROM agent_core_native_reads n
        JOIN agent_actions a USING (core,batch,ordinal) LEFT JOIN agent_local_results s USING (core,batch,ordinal)
        WHERE (n.core,n.request_key)=(?1,?2) ORDER BY n.batch,n.ordinal")?;
    let mut rows = q.query(params![r.core as i64, r.key])?;
    let mut history = Vec::new();
    let mut pending = false;
    while let Some(row) = rows.next()? {
        let stage: u8 = row.get(1)?;
        if stage == 0 {
            pending = true;
            continue;
        }
        ensure!(stage == 3, "Router read is not settled");
        let action = serde_json::from_str::<Decision>(&row.get::<_, String>(2)?)?;
        let result = serde_json::from_str::<LocalResult>(&row.get::<_, String>(3)?)?;
        let (Decision::Read(link), LocalResult::NativeRead(observation)) = (action, result) else {
            anyhow::bail!("Invalid native Router read receipt");
        };
        history.push(WorkerReceipt {
            alias: ALIAS.into(),
            correlation: serde_json::from_str(&row.get::<_, String>(0)?)?,
            arguments: json!({"link":link}),
            error: observation.is_none(),
            result: json!({"observation":observation}),
        });
    }
    Ok((pending, history))
}

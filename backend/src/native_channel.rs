//! DL.Thread.Channel: session-local Actor channels on the Thread store.
use crate::{
    Actor, Request, ThreadId, ThreadPrincipal, ThreadTopic,
    agent_tool::{McpCorrelation, native_object},
    mcp::WorkerReceipt,
    threads::{self, Access, CHANNEL_DOMAIN},
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const ALIAS: &str = "thread";
const MAX_CHANNELS: usize = 32;
const MAX_NAME: usize = 96;
const MAX_POST: usize = 4096;
const PAGE: u32 = 8;
const FIELDS: &[&str] = &["action", "name", "channel_id", "text", "after"];

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_channel_calls(
 id INTEGER PRIMARY KEY, core INTEGER NOT NULL, request TEXT NOT NULL, actor INTEGER NOT NULL,
 call_id TEXT NOT NULL, correlation TEXT NOT NULL, arguments TEXT NOT NULL, receipt TEXT NOT NULL,
 UNIQUE(core,request,actor,call_id));
 CREATE INDEX IF NOT EXISTS native_channel_history ON native_channel_calls(core,request,actor,id);";

#[derive(Debug)]
pub(crate) enum Operation {
    List,
    Create(String),
    Subscribe(ThreadId),
    Unsubscribe(ThreadId),
    Post(ThreadId, String),
    Read(ThreadId, u64),
}

#[derive(Debug)]
pub struct Selection {
    pub(crate) operation: Operation,
    pub(crate) correlation: McpCorrelation,
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","required":["action"],"additionalProperties":true,"properties":{
        "action":{"type":"string","enum":["list","create","subscribe","unsubscribe","post","read"]},
        "name":{"type":"string","maxLength":MAX_NAME,"description":"For create: a new channel name."},
        "channel_id":{"type":"integer","minimum":1,"description":"For subscribe, unsubscribe, post and read: a channel ID returned by thread."},
        "text":{"type":"string","maxLength":MAX_POST,"description":"For post: one message."},
        "after":{"type":"integer","minimum":0,"description":"For read: optional next_after from the previous page; omit for the first page."}
    }})
}

pub(crate) fn parse(args: &Value) -> Result<Operation> {
    let action = args["action"]
        .as_str()
        .context("Expected a thread action")?;
    let fields: &[&str] = match action {
        "list" => &["action"],
        "create" => &["action", "name"],
        "subscribe" | "unsubscribe" => &["action", "channel_id"],
        "post" => &["action", "channel_id", "text"],
        "read" => &["action", "channel_id", "after"],
        _ => anyhow::bail!("Unknown thread action"),
    };
    let args = native_object(args)?;
    ensure!(
        FIELDS
            .iter()
            .all(|key| !args.contains_key(*key) || fields.contains(key)),
        "Incompatible arguments for thread action {action}"
    );
    let natural = |key: &str| {
        args.get(key)
            .and_then(Value::as_u64)
            .filter(|n| i64::try_from(*n).is_ok())
    };
    let channel = || {
        natural("channel_id")
            .filter(|n| *n != 0)
            .map(ThreadId)
            .context("Expected a channel_id from thread")
    };
    let text = |key: &str, max: usize| {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|s| (1..=max).contains(&s.len()))
            .map(str::to_owned)
            .with_context(|| format!("Expected {key} of 1 to {max} UTF-8 bytes"))
    };
    Ok(match action {
        "list" => Operation::List,
        "create" => Operation::Create(text("name", MAX_NAME)?),
        "subscribe" => Operation::Subscribe(channel()?),
        "unsubscribe" => Operation::Unsubscribe(channel()?),
        "post" => Operation::Post(channel()?, text("text", MAX_POST)?),
        "read" => Operation::Read(
            channel()?,
            if args.contains_key("after") {
                natural("after").context("Expected after to be a nonnegative message cursor")?
            } else {
                0
            },
        ),
        _ => unreachable!("validated action"),
    })
}

pub(crate) fn trace_arguments(raw: &str) -> String {
    let Ok(crate::agent_tool::StrictValue(mut args)) = serde_json::from_str(raw) else {
        return "{}".into();
    };
    let Some(fields) = args.as_object_mut() else {
        return "{}".into();
    };
    fields.retain(|name, _| matches!(name.as_str(), "action" | "name" | "channel_id" | "after"));
    args.to_string()
}

/// DL.Thread.Channel.recent: at most MAX_CHANNELS bounded index seeks, then
/// resolve the newest PAGE updates, never a detached inference or a task.
pub(crate) fn recent(
    db: &Connection,
    access: Access<'_>,
    actor: Actor,
) -> Result<Vec<crate::ThreadMessage>> {
    let core = access.core;
    let who = if actor == core {
        ThreadPrincipal::Router
    } else {
        ThreadPrincipal::Worker(actor)
    };
    let (kind, author) = if actor == core {
        (0, 0)
    } else {
        (1, actor as i64)
    };
    let mut joined = db.prepare_cached(
        "SELECT t.id FROM thread_subscriptions s INDEXED BY thread_subscription_worker
        CROSS JOIN threads t ON t.core=s.core AND t.id=s.thread
        WHERE s.core=?1 AND s.worker=?2 AND t.domain=?3 ORDER BY s.thread LIMIT ?4",
    )?;
    let channels = joined.query_map(params![core, actor, CHANNEL_DOMAIN, MAX_CHANNELS], |r| {
        r.get::<_, u64>(0)
    })?;
    let mut newest = db.prepare_cached(
        "SELECT id,author_kind,author FROM thread_messages INDEXED BY thread_history
        WHERE core=?1 AND thread=?2 ORDER BY id DESC LIMIT ?3",
    )?;
    let mut ids = Vec::new();
    for channel in channels {
        let mut rows = newest.query(params![core, channel?, PAGE])?;
        while let Some(row) = rows.next()? {
            if row.get::<_, i64>(1)? != kind || row.get::<_, i64>(2)? != author {
                ids.push(crate::ThreadMessageId(row.get(0)?));
            }
        }
    }
    ids.sort_unstable_by_key(|id| std::cmp::Reverse(*id));
    let mut out = Vec::new();
    for id in ids.into_iter().take(PAGE as usize) {
        if let Some(crate::ThreadObject::Message(message)) =
            threads::resolve_in(db, access, who, &crate::ThreadLink::Message(id))?
        {
            out.push(message);
        }
    }
    Ok(out)
}

#[derive(Deserialize, Serialize)]
enum Stored {
    Result(Value),
    Read {
        channel: ThreadId,
        after: u64,
        through: u64,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Commit {
    Stale,
    Rejected(&'static str),
    Applied,
}

const UNAVAILABLE: Commit = Commit::Rejected(
    "Channel is unavailable. List channels and subscribe before reading or posting.",
);

fn accessible(
    db: &Connection,
    core: Actor,
    actor: Actor,
    channel: ThreadId,
    require_member: bool,
) -> Result<bool> {
    Ok(threads::is_channel(db, core, channel)?
        && (!require_member || threads::subscribed(db, core, channel, actor)?))
}

/// The host holds the owned Actor turn and (for the Core) the exact current
/// Router capture. The writer commits operation and receipt together.
pub(crate) fn stage(
    db: &Connection,
    access: Access<'_>,
    r: &Request,
    actor: Actor,
    pick: &Selection,
) -> Result<Commit> {
    let core = r.core;
    ensure!(
        access.core == core && (actor == core || access.belongs(actor)),
        "Channel Actor is outside the session"
    );
    let request = serde_json::to_string(r)?;
    let claimed = db.execute(
        "INSERT INTO native_channel_calls(core,request,actor,call_id,correlation,arguments,receipt)
        VALUES (?1,?2,?3,?4,?5,'null','null') ON CONFLICT(core,request,actor,call_id) DO NOTHING",
        params![
            core,
            request,
            actor,
            pick.correlation.call_id,
            serde_json::to_string(&pick.correlation)?
        ],
    )?;
    if claimed == 0 {
        return Ok(Commit::Rejected(
            "This channel tool call ID was already used",
        ));
    }
    let rowid = db.last_insert_rowid();
    use Operation::*;
    let (arguments, receipt) = match &pick.operation {
        List => {
            let mut query = db.prepare_cached("SELECT t.id,t.topic_key,
                EXISTS(SELECT 1 FROM thread_subscriptions s WHERE s.core=t.core AND s.thread=t.id AND s.worker=?2)
                FROM threads t WHERE t.core=?1 AND t.domain=?3 ORDER BY t.topic_key LIMIT ?4")?;
            let channels = query.query_map(params![core, actor, CHANNEL_DOMAIN, MAX_CHANNELS], |row| {
                Ok(json!({"channel_id":row.get::<_,u64>(0)?,"name":row.get::<_,String>(1)?,"subscribed":row.get::<_,bool>(2)?}))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            (
                json!({"action":"list"}),
                Stored::Result(json!({"channels":channels})),
            )
        }
        Create(name) => {
            let topic = ThreadTopic {
                domain: CHANNEL_DOMAIN.into(),
                key: name.clone(),
            };
            if threads::find_topic(db, core, &topic)?.is_some() {
                return Ok(Commit::Rejected(
                    "A channel with that name exists. List channels and subscribe to its ID instead.",
                ));
            }
            let full = db.query_row(
                "SELECT count(*) >= ?3 FROM threads WHERE core=?1 AND domain=?2",
                params![core, CHANNEL_DOMAIN, MAX_CHANNELS],
                |row| row.get::<_, bool>(0),
            )?;
            if full {
                return Ok(Commit::Rejected(
                    "The session channel limit has been reached",
                ));
            }
            let id = threads::open_topic(db, core, &topic)?;
            threads::change_member(db, core, id, actor, true)?;
            (
                json!({"action":"create","name":name}),
                Stored::Result(json!({"channel_id":id,"name":name,"subscribed":true})),
            )
        }
        Subscribe(id) | Unsubscribe(id) => {
            let on = matches!(&pick.operation, Subscribe(_));
            if !accessible(db, core, actor, *id, !on)? {
                return Ok(UNAVAILABLE);
            }
            let removed = threads::change_member(db, core, *id, actor, on)?;
            (
                json!({"action":if on {"subscribe"} else {"unsubscribe"},"channel_id":id}),
                Stored::Result(json!({"channel_id":id,"subscribed":on,"reclaimed":removed})),
            )
        }
        Post(id, text) => {
            if !accessible(db, core, actor, *id, true)? {
                return Ok(UNAVAILABLE);
            }
            let author = if actor == core {
                ThreadPrincipal::Router
            } else {
                ThreadPrincipal::Worker(actor)
            };
            let message = threads::append_in(
                db,
                access,
                *id,
                author,
                &format!("actor-channel/{rowid}"),
                text,
                &[],
            )?;
            if actor != core && accessible(db, core, core, *id, true)? {
                crate::agent_routing::stage_worker_message(
                    db,
                    access,
                    actor,
                    Some(r.key),
                    format!("channel/{rowid}"),
                    Some(*id),
                    text.clone(),
                )?;
            }
            // The channel owns the text; execution receipts are not an archive.
            (
                json!({"action":"post","channel_id":id}),
                Stored::Result(json!({"channel_id":id,"message_id":message})),
            )
        }
        Read(id, after) => {
            if !accessible(db, core, actor, *id, true)? {
                return Ok(UNAVAILABLE);
            }
            let messages = threads::history_page(db, core, *id, *after, i64::MAX as u64, PAGE)?;
            (
                json!({"action":"read","channel_id":id,"after":after}),
                Stored::Read {
                    channel: *id,
                    after: *after,
                    through: messages.last().map_or(*after, |m| m.id.0),
                },
            )
        }
    };
    db.execute(
        "UPDATE native_channel_calls SET arguments=?2,receipt=?3 WHERE id=?1",
        params![
            rowid,
            arguments.to_string(),
            serde_json::to_string(&receipt)?
        ],
    )?;
    Ok(Commit::Applied)
}

pub(crate) fn receipts(db: &Connection, r: &Request, actor: Actor) -> Result<Vec<WorkerReceipt>> {
    let mut query = db.prepare_cached(
        "SELECT correlation,arguments,receipt FROM native_channel_calls
        WHERE core=?1 AND request=?2 AND actor=?3 ORDER BY id",
    )?;
    let mut rows = query.query(params![r.core, serde_json::to_string(r)?, actor])?;
    let mut receipts = Vec::new();
    while let Some(row) = rows.next()? {
        let (result, error) = match serde_json::from_str(&row.get::<_, String>(2)?)? {
            Stored::Result(result) => (result, false),
            Stored::Read {
                channel,
                after,
                through,
            } if accessible(db, r.core, actor, channel, true)? => {
                let messages = threads::history_page(db, r.core, channel, after, through, PAGE)?;
                let next = messages.last().map(|m| m.id);
                (
                    json!({"channel_id":channel,"next_after":next,"messages":messages}),
                    false,
                )
            }
            Stored::Read { channel, .. } => (json!({"channel_id":channel,"messages":null}), true),
        };
        receipts.push(WorkerReceipt {
            correlation: serde_json::from_str(&row.get::<_, String>(0)?)?,
            alias: ALIAS.into(),
            arguments: serde_json::from_str(&row.get::<_, String>(1)?)?,
            result,
            error,
        });
    }
    Ok(receipts)
}

//! Local Provider continuation journal. It is neither a timeline nor a tool ledger.
use crate::{Actor, Request, agent_tool::McpProviderBinding, provider_auth::ProviderWire};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_assistant_turns(
    seq INTEGER PRIMARY KEY, core INTEGER NOT NULL, request TEXT NOT NULL, actor INTEGER NOT NULL,
    call_id TEXT NOT NULL, body TEXT NOT NULL, UNIQUE(core,request,actor,call_id));
    CREATE INDEX IF NOT EXISTS native_assistant_order ON native_assistant_turns(core,request,actor,seq);
    CREATE TABLE IF NOT EXISTS native_batch_refusals(
        core INTEGER NOT NULL, request TEXT NOT NULL, actor INTEGER NOT NULL, call_id TEXT NOT NULL,
        detail TEXT NOT NULL, PRIMARY KEY(core,request,actor,call_id)) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS native_context_bases(
        core INTEGER NOT NULL, request TEXT NOT NULL, actor INTEGER NOT NULL,
        body TEXT NOT NULL, PRIMARY KEY(core,request,actor)) WITHOUT ROWID;
    CREATE TABLE IF NOT EXISTS native_context_continuations(
        seq INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, request TEXT NOT NULL,
        actor INTEGER NOT NULL, after_count INTEGER NOT NULL, body TEXT NOT NULL,
        visible INTEGER NOT NULL DEFAULT 1);
    CREATE INDEX IF NOT EXISTS native_context_continuation_order
        ON native_context_continuations(core,request,actor,seq);";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Turn {
    binding: McpProviderBinding,
    scope: [u8; 32],
    pub(crate) call_id: String,
    pub(crate) alias: String,
    /// A completed assistant text reply (no tool call). Provider thinking
    /// fields remain verbatim in `items` and must be replayed with it.
    #[serde(default)]
    reply: bool,
    items: Vec<Value>,
}

impl Turn {
    pub(crate) fn capture(
        binding: McpProviderBinding,
        scope: [u8; 32],
        call_id: String,
        alias: String,
        prefix: &[Value],
        response: &Value,
    ) -> Option<Self> {
        let items = match binding.wire {
            ProviderWire::ChatCompletions => {
                let source = &response["choices"][0]["message"];
                let calls = source["tool_calls"].as_array()?.iter().map(|call| json!({
                    "id":call["id"],"type":"function","function":{
                        "name":call["function"]["name"],"arguments":call["function"]["arguments"]
                    }
                })).collect::<Vec<_>>();
                let mut message =
                    json!({"role":"assistant","content":source["content"],"tool_calls":calls});
                copy_reasoning(source, &mut message);
                vec![message]
            }
            ProviderWire::Messages => {
                let mut items = prefix.to_vec();
                let content = response["content"]
                    .as_array()?
                    .iter()
                    .filter(|block| {
                        matches!(
                            block["type"].as_str(),
                            Some(
                                "thinking"
                                    | "redacted_thinking"
                                    | "text"
                                    | "tool_use"
                                    | "server_tool_use"
                                    | "web_search_tool_result"
                            )
                        )
                    })
                    .collect::<Vec<_>>();
                items.push(json!({"role":"assistant","content":content}));
                items
            }
            ProviderWire::Responses | ProviderWire::CodexEvents => response["output"]
                .as_array()?
                .iter()
                .filter(|item| {
                    matches!(
                        item["type"].as_str(),
                        Some("reasoning" | "message" | "function_call" | "web_search_call")
                    )
                })
                .cloned()
                .collect(),
            ProviderWire::Gemini => {
                let source = &response["choices"][0]["message"];
                let calls = source["tool_calls"]
                    .as_array()?
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call["id"],
                            "type": "function",
                            "function": {
                                "name": call["function"]["name"],
                                "arguments": call["function"]["arguments"]
                            }
                        })
                    })
                    .collect::<Vec<_>>();
                let mut message = json!({
                    "role": "assistant",
                    "content": source["content"],
                    "tool_calls": calls,
                });
                if let Some(parts) = source.get("gemini_parts") {
                    message["gemini_parts"] = parts.clone();
                }
                copy_reasoning(source, &mut message);
                vec![message]
            }
        };
        let turn = Self {
            binding,
            scope,
            call_id,
            alias,
            reply: false,
            items,
        };
        turn.matches_call().then_some(turn)
    }

    /// Capture a completed assistant text reply. Requests carrying tools must
    /// pass back every prior assistant reasoning item, including turns that
    /// made no tool call.
    pub(crate) fn capture_reply(
        binding: McpProviderBinding,
        scope: [u8; 32],
        prefix: &[Value],
        response: &Value,
    ) -> Option<Self> {
        let items = match binding.wire {
            ProviderWire::ChatCompletions => {
                let source = &response["choices"][0]["message"];
                if source["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                {
                    return None;
                }
                let mut message = json!({
                    "role": "assistant",
                    "content": source["content"].clone(),
                });
                copy_reasoning(source, &mut message);
                vec![message]
            }
            ProviderWire::Messages => {
                let mut items = prefix.to_vec();
                let content = response["content"]
                    .as_array()?
                    .iter()
                    .filter(|block| {
                        matches!(
                            block["type"].as_str(),
                            Some(
                                "thinking"
                                    | "redacted_thinking"
                                    | "text"
                                    | "server_tool_use"
                                    | "web_search_tool_result"
                            )
                        )
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                items.push(json!({"role":"assistant","content":content}));
                items
            }
            ProviderWire::Responses | ProviderWire::CodexEvents => response["output"]
                .as_array()?
                .iter()
                .filter(|item| {
                    matches!(
                        item["type"].as_str(),
                        Some("reasoning" | "message" | "web_search_call")
                    )
                })
                .cloned()
                .collect(),
            ProviderWire::Gemini => {
                let source = &response["choices"][0]["message"];
                if source["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                {
                    return None;
                }
                let mut message = json!({
                    "role": "assistant",
                    "content": source["content"],
                });
                if let Some(parts) = source.get("gemini_parts") {
                    message["gemini_parts"] = parts.clone();
                }
                copy_reasoning(source, &mut message);
                vec![message]
            }
        };
        let mut random = [0u8; 16];
        let _ = getrandom::fill(&mut random);
        let reply_uuid = uuid::Builder::from_random_bytes(random).into_uuid();
        Some(Self {
            binding,
            scope,
            call_id: format!("reply-{reply_uuid}"),
            alias: String::new(),
            reply: true,
            items,
        })
    }

    pub(crate) fn is_reply(&self) -> bool {
        self.reply
    }

    pub(crate) fn permits_reply(&self, binding: &McpProviderBinding, scope: &[u8; 32]) -> bool {
        self.reply && self.binding.permits_history(binding) && &self.scope == scope
    }

    fn matches_call(&self) -> bool {
        self.calls().first() == Some(&(self.call_id.as_str(), self.alias.as_str()))
    }

    pub(crate) fn calls(&self) -> Vec<(&str, &str)> {
        match self.binding.wire {
            ProviderWire::ChatCompletions | ProviderWire::Gemini => self
                .items
                .first()
                .and_then(|m| m["tool_calls"].as_array())
                .into_iter()
                .flatten()
                .filter_map(|call| Some((call["id"].as_str()?, call["function"]["name"].as_str()?)))
                .collect(),
            ProviderWire::Messages => self
                .items
                .iter()
                .filter_map(|message| message["content"].as_array())
                .flatten()
                .filter(|item| item["type"] == "tool_use")
                .filter_map(|call| Some((call["id"].as_str()?, call["name"].as_str()?)))
                .collect(),
            ProviderWire::Responses | ProviderWire::CodexEvents => self
                .items
                .iter()
                .filter(|item| item["type"] == "function_call")
                .filter_map(|call| Some((call["call_id"].as_str()?, call["name"].as_str()?)))
                .collect(),
        }
    }

    pub(crate) fn permits(
        &self,
        binding: &McpProviderBinding,
        scope: &[u8; 32],
        id: &str,
        alias: &str,
    ) -> bool {
        self.binding.permits_history(binding)
            && &self.scope == scope
            && self.call_id == id
            && self.alias == alias
            && self.matches_call()
    }

    pub(crate) fn append(&self, messages: &mut Vec<Value>) {
        messages.extend(self.items.iter().cloned());
    }

    /// The correction path never feeds rejected input back to the Provider.
    pub(crate) fn append_scrubbed(&self, messages: &mut Vec<Value>) {
        self.append_refusals(messages, |id| id == self.call_id);
    }

    pub(crate) fn append_refusals(&self, messages: &mut Vec<Value>, scrub: impl Fn(&str) -> bool) {
        let mut items = self.items.clone();
        match self.binding.wire {
            ProviderWire::ChatCompletions | ProviderWire::Gemini => {
                for call in items[0]["tool_calls"].as_array_mut().into_iter().flatten() {
                    if call["id"].as_str().is_some_and(&scrub) {
                        call["function"]["arguments"] = json!("{}");
                    }
                }
                if self.binding.wire == ProviderWire::Gemini {
                    for part in items
                        .iter_mut()
                        .filter_map(|message| message["gemini_parts"].as_array_mut())
                        .flatten()
                    {
                        let call = &mut part["functionCall"];
                        if call["id"].as_str().is_some_and(&scrub) {
                            call["args"] = json!({});
                        }
                    }
                }
            }
            ProviderWire::Messages => {
                for call in items
                    .iter_mut()
                    .filter_map(|message| message["content"].as_array_mut())
                    .flatten()
                    .filter(|item| {
                        item["type"] == "tool_use" && item["id"].as_str().is_some_and(&scrub)
                    })
                {
                    call["input"] = json!({});
                }
            }
            ProviderWire::Responses | ProviderWire::CodexEvents => {
                for call in items.iter_mut().filter(|item| {
                    item["type"] == "function_call" && item["call_id"].as_str().is_some_and(&scrub)
                }) {
                    call["arguments"] = json!("{}");
                }
            }
        }
        messages.extend(items);
    }
}

fn copy_reasoning(source: &Value, message: &mut Value) {
    for field in ["reasoning_content", "reasoning"] {
        if let Some(value @ Value::String(_)) = source.get(field) {
            message[field] = value.clone();
        }
    }
}

pub(crate) fn refuse(
    db: &Connection,
    request: &Request,
    actor: Actor,
    id: &str,
    detail: &str,
) -> Result<()> {
    db.execute(
        "INSERT INTO native_batch_refusals VALUES (?1,?2,?3,?4,?5) ON CONFLICT DO NOTHING",
        params![
            request.core,
            serde_json::to_string(request)?,
            actor,
            id,
            detail
        ],
    )?;
    Ok(())
}

pub(crate) fn refusals(
    db: &Connection,
    request: &Request,
    actor: Actor,
) -> Result<std::collections::BTreeMap<String, String>> {
    let mut query = db.prepare_cached(
        "SELECT call_id,detail FROM native_batch_refusals WHERE (core,request,actor)=(?1,?2,?3)",
    )?;
    let rows = query.query_map(
        params![request.core, serde_json::to_string(request)?, actor],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn record(db: &Connection, request: &Request, actor: Actor, turn: &Turn) -> Result<()> {
    db.execute("INSERT INTO native_assistant_turns(core,request,actor,call_id,body) VALUES (?1,?2,?3,?4,?5)
        ON CONFLICT(core,request,actor,call_id) DO NOTHING",
        params![request.core, serde_json::to_string(request)?, actor, turn.call_id, serde_json::to_string(turn)?])?;
    Ok(())
}

pub(crate) fn journal(db: &Connection, request: &Request, actor: Actor) -> Result<Vec<Turn>> {
    let mut query = db.prepare_cached(
        "SELECT call_id,body FROM native_assistant_turns
        WHERE (core,request,actor)=(?1,?2,?3) ORDER BY seq",
    )?;
    let mut rows = query.query(params![
        request.core,
        serde_json::to_string(request)?,
        actor
    ])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let turn: Turn = serde_json::from_str(&row.get::<_, String>(1)?)?;
        ensure!(
            row.get::<_, String>(0)? == turn.call_id && (turn.reply || turn.matches_call()),
            "Invalid Provider assistant journal row"
        );
        out.push(turn);
    }
    Ok(out)
}

/// Persist the stable initial user payload for one request/actor. Later calls
/// reuse the exact stored value so neither mutable task context nor skill/thread
/// listings rewrite the Provider prefix. The boolean is true when a new base
/// was inserted.
pub(crate) fn context_base(
    db: &Connection,
    request: &Request,
    actor: Actor,
    build: impl FnOnce() -> Value,
) -> Result<(Value, bool)> {
    let key = serde_json::to_string(request)?;
    if let Some(body) = db
        .query_row(
            "SELECT body FROM native_context_bases WHERE (core,request,actor)=(?1,?2,?3)",
            params![request.core, key, actor],
            |row| row.get::<_, String>(0),
        )
        .optional()?
    {
        return Ok((serde_json::from_str(&body)?, false));
    }
    let value = build();
    db.execute(
        "INSERT INTO native_context_bases(core,request,actor,body) VALUES (?1,?2,?3,?4)",
        params![request.core, key, actor, serde_json::to_string(&value)?],
    )?;
    Ok((value, true))
}

/// Remember the dynamic part already present in the initial merged payload,
/// without emitting it as a second user message on the first request.
pub(crate) fn record_initial_continuation(
    db: &Connection,
    request: &Request,
    actor: Actor,
    payload: &Value,
) -> Result<()> {
    db.execute(
        "INSERT INTO native_context_continuations(core,request,actor,after_count,body,visible)
         VALUES (?1,?2,?3,0,?4,0)",
        params![
            request.core,
            serde_json::to_string(request)?,
            actor,
            serde_json::to_string(payload)?
        ],
    )?;
    Ok(())
}

/// Append one immutable continuation payload after the native journal count
/// visible when it was first produced. Repeating the same payload (Provider
/// retry or a tool step with unchanged dynamic context) does not add a second
/// message.
pub(crate) fn record_continuation(
    db: &Connection,
    request: &Request,
    actor: Actor,
    after_count: usize,
    payload: &Value,
) -> Result<()> {
    let key = serde_json::to_string(request)?;
    let body = serde_json::to_string(payload)?;
    let last: Option<String> = db
        .query_row(
            "SELECT body FROM native_context_continuations
             WHERE (core,request,actor)=(?1,?2,?3) ORDER BY seq DESC LIMIT 1",
            params![request.core, key, actor],
            |row| row.get(0),
        )
        .optional()?;
    if last.as_deref() == Some(body.as_str()) {
        return Ok(());
    }
    db.execute(
        "INSERT INTO native_context_continuations(core,request,actor,after_count,body,visible)
         VALUES (?1,?2,?3,?4,?5,1)",
        params![request.core, key, actor, after_count as i64, body],
    )?;
    Ok(())
}

pub(crate) fn continuations(
    db: &Connection,
    request: &Request,
    actor: Actor,
) -> Result<Vec<(usize, Value)>> {
    let mut query = db.prepare_cached(
        "SELECT after_count,body FROM native_context_continuations
         WHERE (core,request,actor)=(?1,?2,?3) AND visible=1 ORDER BY seq",
    )?;
    let rows = query.query_map(
        params![request.core, serde_json::to_string(request)?, actor],
        |row| Ok((row.get::<_, i64>(0)? as usize, row.get::<_, String>(1)?)),
    )?;
    rows.map(|row| {
        let (after_count, body) = row?;
        Ok((after_count, serde_json::from_str(&body)?))
    })
    .collect()
}

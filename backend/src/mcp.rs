//! DL.AgentMcp: one Session-scoped approval and receipt ledger for both transports.
mod http;
mod schema;
mod wire;

use crate::{
    Actor, Request,
    agent_tool::{McpCorrelation, McpSelectionBound},
    kernel::Turn,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::PathBuf,
    time::{Duration, Instant},
};

const VERSION: &str = "2025-06-18";
const DEADLINE: Duration = Duration::from_secs(30);
const MAX_CALL: usize = 16 * 1024;
pub(crate) const MAX_WORKER: usize = 8;
const MAX_RECEIPT: usize = 8192;
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS mcp_stdio_epoch(id INTEGER PRIMARY KEY CHECK(id=1), epoch INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS mcp_stdio_calls(
 id INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, worker INTEGER NOT NULL,
 epoch INTEGER NOT NULL, revision INTEGER NOT NULL, name TEXT NOT NULL, arguments TEXT NOT NULL,
 reason TEXT NOT NULL, status INTEGER NOT NULL, generation INTEGER, rpc INTEGER, receipt TEXT);
CREATE INDEX IF NOT EXISTS mcp_stdio_outstanding ON mcp_stdio_calls(core,epoch) WHERE status=3;
CREATE INDEX IF NOT EXISTS mcp_stdio_owner ON mcp_stdio_calls(core,worker,status);
CREATE TABLE IF NOT EXISTS mcp_stdio_worker_grants(id INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS mcp_stdio_worker_bindings(
 id INTEGER PRIMARY KEY, core INTEGER NOT NULL, request TEXT NOT NULL, correlation TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS mcp_stdio_worker_request ON mcp_stdio_worker_bindings(core,request,id);";

#[derive(Debug)]
pub struct McpStdioOptions {
    /// An installed, trusted executable. No shell is used. It is not a DL sandbox.
    pub program: PathBuf,
    pub args: Vec<OsString>,
}

pub struct McpHttpOptions {
    /// Trusted host endpoint, HTTPS or loopback IP over HTTP. Redirects are not followed.
    pub endpoint: String,
    /// Optional token kept in memory only, never sent to the model.
    pub bearer: Option<String>,
}

#[derive(Clone, Debug)]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
}

#[derive(Clone, Debug)]
pub struct McpCatalog {
    pub epoch: u64,
    pub revision: u64,
    pub tools: Vec<McpTool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpCallStatus {
    Pending,
    Approved,
    Denied,
    Issued,
    Unknown,
    Settled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpReceipt {
    Success(Value),
    ToolError(Vec<String>),
    RpcError { code: i64, message: String },
}

#[derive(Debug)]
pub struct McpApplication {
    pub id: u64,
    pub session: Actor,
    pub worker: Actor,
    pub epoch: u64,
    pub revision: u64,
    pub name: String,
    pub arguments: Value,
    pub reason: String,
    pub status: McpCallStatus,
    pub receipt: Option<McpReceipt>,
}

pub(crate) struct WorkerOffer {
    pub id: u64,
    pub name: String,
    pub arguments: Value,
    pub schema: Value,
}

fn alias(id: u64) -> String {
    format!("dl_mcp_{id}")
}

impl WorkerOffer {
    pub fn alias(&self) -> String {
        alias(self.id)
    }
}

pub(crate) struct WorkerReceipt {
    pub correlation: McpCorrelation,
    pub alias: String,
    pub arguments: Value,
    pub result: Value,
    pub error: bool,
}

pub(crate) enum WorkerHistory {
    Ready(Vec<WorkerReceipt>),
    AwaitReceipt,
    Unknown,
}

pub(crate) fn worker_history(s: &Store, request: &Request, worker: Actor) -> Result<WorkerHistory> {
    let db = s.mcp_db();
    let key = serde_json::to_string(request)?;
    let mut query = db.prepare_cached(
        "SELECT c.id,c.status,c.arguments,c.receipt,b.correlation
        FROM mcp_stdio_worker_bindings b JOIN mcp_stdio_calls c ON c.id=b.id AND c.core=b.core
        WHERE b.core=?1 AND b.request=?2 AND c.worker=?3 ORDER BY b.id LIMIT ?4",
    )?;
    let mut records = query.query(params![request.core as i64, key, worker as i64, MAX_WORKER])?;
    let mut history = Vec::new();
    while let Some(row) = records.next()? {
        match row.get::<_, u8>(1)? {
            3 => return Ok(WorkerHistory::AwaitReceipt),
            4 => return Ok(WorkerHistory::Unknown),
            5 => {
                let raw: String = row.get(3)?;
                let (result, error) = if raw.len() <= MAX_RECEIPT {
                    let decoded: McpReceipt = serde_json::from_str(&raw)?;
                    let error = !matches!(decoded, McpReceipt::Success(_));
                    (serde_json::to_value(decoded)?, error)
                } else {
                    (
                        json!({"omitted":"MCP receipt exceeds the model context budget"}),
                        true,
                    )
                };
                history.push(WorkerReceipt {
                    correlation: serde_json::from_str(&row.get::<_, String>(4)?)?,
                    alias: alias(row.get(0)?),
                    arguments: serde_json::from_str(&row.get::<_, String>(2)?)?,
                    result,
                    error,
                });
            }
            _ => anyhow::bail!("Invalid durable Worker MCP invocation"),
        }
    }
    Ok(WorkerHistory::Ready(history))
}

#[derive(Default)]
pub(crate) struct Stdio {
    peers: BTreeMap<Actor, Peer>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initializing,
    AwaitingInitializedAck,
    Discovering,
    Ready,
}

struct Peer {
    epoch: u64,
    generation: u64,
    wire: wire::Transport,
    phase: Phase,
    next_rpc: u64,
    revision: u64,
    tools: Vec<McpTool>,
    staging: Vec<McpTool>,
    names: BTreeSet<String>,
    cursors: BTreeSet<String>,
    discovery: Option<(u64, Instant)>,
    pending: BTreeMap<u64, Pending>,
    dead: bool,
}

struct Pending {
    id: u64,
    worker: Actor,
    request: Option<Request>,
    deadline: Instant,
    output: Value,
    receipt: Option<McpReceipt>,
    issued: wire::Issued,
    cancelling: bool,
}

impl Peer {
    fn rpc(&mut self) -> Result<u64> {
        ensure!(
            self.next_rpc < i64::MAX as u64,
            "MCP RPC identities exhausted"
        );
        let rpc = self.next_rpc;
        self.next_rpc += 1;
        Ok(rpc)
    }

    fn list(&mut self, cursor: Option<String>) -> Result<()> {
        let rpc = self.rpc()?;
        let params = cursor.map_or_else(|| json!({}), |c| json!({"cursor":c}));
        self.wire
            .send(json!({"jsonrpc":"2.0","id":rpc,"method":"tools/list","params":params}))?;
        self.discovery = Some((rpc, Instant::now() + DEADLINE));
        Ok(())
    }

    fn reset_list(&mut self) -> Result<()> {
        self.phase = Phase::Discovering;
        self.tools.clear();
        self.staging.clear();
        self.names.clear();
        self.cursors.clear();
        self.list(None)
    }

    fn tool(&self, a: &McpApplication) -> Option<&McpTool> {
        if self.dead
            || self.wire.closed()
            || self.phase != Phase::Ready
            || self.epoch != a.epoch
            || self.revision != a.revision
        {
            return None;
        }
        self.tools
            .iter()
            .find(|t| t.name == a.name && schema::valid(&t.input_schema, &a.arguments, 32))
    }

    fn frame(&mut self, epoch: u64, v: Value) -> Result<()> {
        if !self.dead && epoch == self.epoch {
            ensure!(v["jsonrpc"] == "2.0", "Invalid MCP JSON-RPC version");
            if let Some(method) = wire::server_method(&v) {
                if let Some(id) = v.get("id") {
                    ensure!(
                        id.is_string() || id.as_i64().is_some(),
                        "Invalid MCP peer request ID"
                    );
                    let reply = if method == "ping" {
                        json!({"result":{}})
                    } else {
                        json!({"error":{"code":-32601,"message":"Method not supported"}})
                    };
                    let mut reply = reply;
                    reply["jsonrpc"] = "2.0".into();
                    reply["id"] = id.clone();
                    self.wire.send(reply)?;
                } else if method == "notifications/tools/list_changed"
                    && matches!(self.phase, Phase::Ready | Phase::Discovering)
                {
                    self.reset_list()?;
                }
                return Ok(());
            }
            // Ignore late cancellation responses without interpreting their
            // payload. A server message cannot use this response path.
            if v.get("method").is_none()
                && v.get("id")
                    .and_then(Value::as_u64)
                    .and_then(|rpc| self.pending.get(&rpc))
                    .is_some_and(|p| p.cancelling)
            {
                return Ok(());
            }
            let rpc = wire::reply_id(&v).context("Invalid MCP response envelope")?;
            let result = v.get("result");
            let error = v.get("error");
            if self.discovery.is_some_and(|(q, _)| q == rpc) {
                let result = result.context("MCP discovery refused by server")?;
                if self.phase == Phase::Initializing {
                    ensure!(
                        rpc == 1
                            && result["protocolVersion"] == VERSION
                            && result["capabilities"]["tools"].is_object(),
                        "MCP peer does not provide the required protocol and tools capability"
                    );
                    self.wire
                        .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
                    if matches!(self.wire, wire::Transport::Http(_)) {
                        self.phase = Phase::AwaitingInitializedAck;
                        self.discovery = Some((1, Instant::now() + DEADLINE));
                    } else {
                        self.reset_list()?;
                    }
                } else {
                    self.page(result)?;
                }
            } else if let Some(p) = self.pending.get_mut(&rpc)
                && p.receipt.is_none()
            {
                p.receipt = Some(parse_receipt(result, error, &p.output)?);
            }
        }
        Ok(())
    }

    fn page(&mut self, result: &Value) -> Result<()> {
        for item in result["tools"]
            .as_array()
            .context("Invalid MCP tool list")?
        {
            let name = item["name"]
                .as_str()
                .filter(|n| !n.is_empty() && n.len() <= 256)
                .context("Invalid MCP tool name")?;
            ensure!(
                self.names.len() < 512 && self.names.insert(name.to_owned()),
                "Duplicate or excessive MCP tool names"
            );
            let (input, output) = (&item["inputSchema"], &item["outputSchema"]);
            if input["type"] == "object"
                && output["type"] == "object"
                && schema::supported(input, 32)
                && schema::supported(output, 32)
            {
                self.staging.push(McpTool {
                    name: name.into(),
                    description: item["description"]
                        .as_str()
                        .filter(|s| s.len() <= 4096)
                        .unwrap_or_default()
                        .into(),
                    input_schema: input.clone(),
                    output_schema: output.clone(),
                });
            }
        }
        if let Some(cursor) = result.get("nextCursor").filter(|c| !c.is_null()) {
            let cursor = cursor
                .as_str()
                .filter(|c| !c.is_empty() && c.len() <= 4096)
                .context("Invalid MCP list cursor")?;
            ensure!(
                self.cursors.len() < 64 && self.cursors.insert(cursor.into()),
                "Repeated or excessive MCP list cursors"
            );
            self.list(Some(cursor.into()))?;
        } else {
            self.revision = self
                .revision
                .checked_add(1)
                .filter(|r| *r <= i64::MAX as u64)
                .context("MCP catalog revisions exhausted")?;
            self.tools = std::mem::take(&mut self.staging);
            self.discovery = None;
            self.phase = Phase::Ready;
        }
        Ok(())
    }
}

fn parse_receipt(
    result: Option<&Value>,
    error: Option<&Value>,
    output: &Value,
) -> Result<McpReceipt> {
    if let Some(error) = error {
        return Ok(McpReceipt::RpcError {
            code: error["code"].as_i64().context("Invalid MCP error code")?,
            message: error["message"]
                .as_str()
                .context("Invalid MCP error message")?
                .into(),
        });
    }
    let result = result.context("Missing MCP result")?;
    let blocks = result["content"]
        .as_array()
        .context("Invalid MCP result content")?;
    match result.get("isError").map(Value::as_bool) {
        Some(None) => anyhow::bail!("Invalid MCP result error flag"),
        Some(Some(true)) => Ok(McpReceipt::ToolError(
            blocks
                .iter()
                .map(|b| {
                    ensure!(b["type"] == "text", "Unsupported MCP error block");
                    Ok(b["text"].as_str().context("Invalid MCP error text")?.into())
                })
                .collect::<Result<_>>()?,
        )),
        _ => {
            let structured = &result["structuredContent"];
            ensure!(
                schema::valid(output, structured, 32),
                "MCP structured result does not match the offered schema"
            );
            Ok(McpReceipt::Success(structured.clone()))
        }
    }
}

impl Stdio {
    pub(crate) fn connect(
        &mut self,
        s: &Store,
        core: Actor,
        mut options: McpStdioOptions,
    ) -> Result<u64> {
        ensure!(
            options.program.is_absolute(),
            "MCP executable path must be absolute"
        );
        options.program = options.program.canonicalize()?;
        ensure!(options.program.is_file(), "MCP executable is not a file");
        self.connect_with(s, core, |epoch| {
            Ok(wire::Transport::Stdio(wire::Pipe::spawn(epoch, options)?))
        })
    }

    pub(crate) fn connect_http(
        &mut self,
        s: &Store,
        core: Actor,
        options: McpHttpOptions,
    ) -> Result<u64> {
        self.connect_route(s, core, http::Route::new(options)?)
    }

    fn connect_route(&mut self, s: &Store, core: Actor, route: http::Route) -> Result<u64> {
        self.connect_with(s, core, |epoch| {
            Ok(wire::Transport::Http(http::Http::new(epoch, route)))
        })
    }

    fn connect_with(
        &mut self,
        s: &Store,
        core: Actor,
        spawn: impl FnOnce(u64) -> Result<wire::Transport>,
    ) -> Result<u64> {
        ensure!(
            s.foreground && s.kernel.online() && s.active_session(core),
            "MCP Session is unavailable"
        );
        ensure!(
            self.peers.len() < 16 || self.peers.contains_key(&core),
            "Too many MCP peers"
        );
        self.disconnect(s, core)?;
        let tx = s.mcp_db().unchecked_transaction()?;
        let epoch: u64 = tx.query_row(
            "INSERT INTO mcp_stdio_epoch VALUES (1,1) ON CONFLICT(id) DO UPDATE
            SET epoch=epoch+1 WHERE epoch<9223372036854775807 RETURNING epoch",
            [],
            |r| r.get(0),
        )?;
        tx.commit()?;
        let wire = spawn(epoch)?;
        wire.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":VERSION,"capabilities":{},"clientInfo":{"name":"Daat Locus","version":env!("CARGO_PKG_VERSION")}}}))?;
        self.peers.insert(
            core,
            Peer {
                epoch,
                generation: s.generation,
                wire,
                phase: Phase::Initializing,
                next_rpc: 2,
                revision: 0,
                tools: vec![],
                staging: vec![],
                names: BTreeSet::new(),
                cursors: BTreeSet::new(),
                discovery: Some((1, Instant::now() + DEADLINE)),
                pending: BTreeMap::new(),
                dead: false,
            },
        );
        Ok(epoch)
    }

    pub(crate) fn disconnect(&mut self, s: &Store, core: Actor) -> Result<()> {
        if let Some(peer) = self.peers.get(&core) {
            s.mcp_db().execute(
                "UPDATE mcp_stdio_calls SET status=4 WHERE core=?1 AND epoch=?2 AND status=3",
                params![core as i64, peer.epoch],
            )?;
            self.peers.remove(&core);
        }
        Ok(())
    }

    fn live(s: &Store, core: Actor, worker: Actor) -> bool {
        s.foreground
            && s.kernel.online()
            && s.active_session(core)
            && s.kernel.workers.get(&worker) == Some(&core)
    }

    pub(crate) fn catalog(&self, s: &Store, core: Actor) -> Option<McpCatalog> {
        let p = self.peers.get(&core)?;
        (s.foreground
            && s.kernel.online()
            && s.active_session(core)
            && p.generation == s.generation
            && p.phase == Phase::Ready
            && !p.dead
            && !p.wire.closed())
        .then(|| McpCatalog {
            epoch: p.epoch,
            revision: p.revision,
            tools: p.tools.clone(),
        })
    }

    pub(crate) fn apply(
        &self,
        s: &Store,
        core: Actor,
        worker: Actor,
        epoch: u64,
        revision: u64,
        name: String,
        arguments: Value,
        reason: &str,
    ) -> Result<u64> {
        let peer = self.peers.get(&core).context("MCP peer is unavailable")?;
        let a = McpApplication {
            id: 0,
            session: core,
            worker,
            epoch,
            revision,
            name,
            arguments,
            reason: reason.into(),
            status: McpCallStatus::Pending,
            receipt: None,
        };
        let encoded = serde_json::to_string(&a.arguments)?;
        ensure!(
            Self::live(s, core, worker)
                && peer.generation == s.generation
                && (1..=4096).contains(&reason.len())
                && encoded.len() <= MAX_CALL
                && peer.tool(&a).is_some(),
            "MCP application exceeds the current Worker or catalog scope"
        );
        let db = s.mcp_db();
        db.execute("INSERT INTO mcp_stdio_calls(core,worker,epoch,revision,name,arguments,reason,status) VALUES (?1,?2,?3,?4,?5,?6,?7,0)",
            params![core as i64,worker as i64,epoch,revision,a.name,encoded,reason])?;
        Ok(db.last_insert_rowid() as u64)
    }

    pub(crate) fn review(
        &self,
        s: &Store,
        core: Actor,
        id: u64,
        approve: bool,
        expose_to_worker: bool,
    ) -> Result<Option<bool>> {
        if !s.foreground || !s.active_session(core) {
            return Ok(None);
        }
        let Some(a) = application(s, core, id)?.filter(|a| a.status == McpCallStatus::Pending)
        else {
            return Ok(None);
        };
        let approved = approve
            && Self::live(s, core, a.worker)
            && self
                .peers
                .get(&core)
                .is_some_and(|p| p.generation == s.generation && p.tool(&a).is_some());
        let tx = s.mcp_db().unchecked_transaction()?;
        let n = tx.execute(
            "UPDATE mcp_stdio_calls SET status=?3 WHERE core=?1 AND id=?2 AND status=0",
            params![core as i64, id, if approved { 1 } else { 2 }],
        )?;
        if n == 1 && approved && expose_to_worker {
            tx.execute("INSERT INTO mcp_stdio_worker_grants(id) VALUES (?1)", [id])?;
        }
        tx.commit()?;
        Ok((n == 1).then_some(approved))
    }

    pub(crate) fn issue(&mut self, s: &Store, core: Actor, id: u64) -> Result<()> {
        let a = application(s, core, id)?
            .filter(|a| a.status == McpCallStatus::Approved)
            .context("MCP call has no pending approval")?;
        ensure!(
            self.send_approved(s, a, None)?,
            "MCP connection or approved invocation is unavailable"
        );
        Ok(())
    }

    fn worker_turn(s: &Store, generation: u64, request: &Request, turn: Turn) -> bool {
        s.generation == generation
            && !request.children.is_empty()
            && Self::live(s, request.core, turn.actor)
            && s.kernel.owns(request, turn)
            && s.kernel.jobs.get(request).is_some_and(|j| j.phase.live())
            && crate::runner::terminal_lineage(&s.kernel, request)
            && !s.kernel.superseded(request)
    }

    pub(crate) fn worker_offers(
        &self,
        s: &Store,
        generation: u64,
        r: &Request,
        t: Turn,
    ) -> Result<Vec<WorkerOffer>> {
        let Some(p) = self.peers.get(&r.core).filter(|p| {
            p.generation == generation && p.phase == Phase::Ready && !p.dead && !p.wire.closed()
        }) else {
            return Ok(Vec::new());
        };
        if !Self::worker_turn(s, generation, r, t) {
            return Ok(Vec::new());
        }
        let mut query = s.mcp_db().prepare_cached("SELECT c.id FROM mcp_stdio_calls c
            JOIN mcp_stdio_worker_grants g ON g.id=c.id
            WHERE c.core=?1 AND c.worker=?2 AND c.status=1 AND c.epoch=?3 AND c.revision=?4 ORDER BY c.id LIMIT ?5")?;
        let keys = query.query_map(
            params![
                r.core as i64,
                t.actor as i64,
                p.epoch,
                p.revision,
                MAX_WORKER
            ],
            |row| row.get::<_, u64>(0),
        )?;
        let mut offers = Vec::new();
        for id in keys {
            let Some(a) = application(s, r.core, id?)? else {
                continue;
            };
            let Some(tool) = p.tool(&a) else {
                continue;
            };
            offers.push(WorkerOffer {
                id: a.id,
                name: a.name,
                arguments: a.arguments,
                schema: tool.input_schema.clone(),
            });
        }
        Ok(offers)
    }

    pub(crate) fn worker_issue(
        &mut self,
        s: &Store,
        generation: u64,
        r: &Request,
        t: Turn,
        call: &McpSelectionBound,
    ) -> Result<bool> {
        if !Self::worker_turn(s, generation, r, t) {
            return Ok(false);
        }
        let Some(row) = application(s, r.core, call.selection.approval)? else {
            return Ok(false);
        };
        if row.worker != t.actor
            || row.status != McpCallStatus::Approved
            || row.arguments != call.selection.arguments
        {
            return Ok(false);
        }
        let correlation = McpCorrelation {
            binding: call.binding.clone(),
            call_id: call.selection.call_id.clone(),
        };
        self.send_approved(s, row, Some((r, correlation)))
    }

    fn send_approved(
        &mut self,
        s: &Store,
        a: McpApplication,
        worker: Option<(&Request, McpCorrelation)>,
    ) -> Result<bool> {
        let (core, id) = (a.session, a.id);
        let Some(p) = self.peers.get_mut(&core) else {
            return Ok(false);
        };
        if !Self::live(s, core, a.worker) || p.generation != s.generation || p.pending.len() >= 16 {
            return Ok(false);
        }
        let Some(tool) = p.tool(&a) else {
            return Ok(false);
        };
        let output = tool.output_schema.clone();
        let rpc = p.rpc()?;
        let packet = json!({"jsonrpc":"2.0","id":rpc,"method":"tools/call","params":{"name":a.name,"arguments":a.arguments}});
        let tx = s.mcp_db().unchecked_transaction()?;
        let request = worker.as_ref().map(|(request, _)| (*request).clone());
        if let Some((request, correlation)) = worker {
            let consent: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM mcp_stdio_worker_grants WHERE id=?1)",
                [id],
                |r| r.get(0),
            )?;
            if !consent {
                return Ok(false);
            }
            let encoded = serde_json::to_string(request)?;
            let count: usize = tx.query_row(
                "SELECT count(*) FROM mcp_stdio_worker_bindings WHERE core=?1 AND request=?2",
                params![core as i64, encoded],
                |r| r.get(0),
            )?;
            if count >= MAX_WORKER {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO mcp_stdio_worker_bindings VALUES (?1,?2,?3,?4)",
                params![
                    id,
                    core as i64,
                    encoded,
                    serde_json::to_string(&correlation)?
                ],
            )?;
        }
        // The one-shot send path sees only committed state, including the
        // durable Worker association when there is one.
        ensure!(tx.execute("UPDATE mcp_stdio_calls SET status=3,generation=?3,rpc=?4 WHERE core=?1 AND id=?2 AND status=1",
            params![core as i64,id,s.generation,rpc])? == 1, "MCP call is no longer approved");
        tx.execute("DELETE FROM mcp_stdio_worker_grants WHERE id=?1", [id])?;
        tx.commit()?;
        let Ok(issued) = p.wire.issue_call(packet) else {
            p.dead = true;
            return Ok(true);
        };
        p.pending.insert(
            rpc,
            Pending {
                id,
                worker: a.worker,
                request,
                deadline: Instant::now() + DEADLINE,
                output,
                receipt: None,
                issued,
                cancelling: false,
            },
        );
        Ok(true)
    }

    /// Called only after durable logical cancellation. The pending slot was
    /// installed from the committed Worker association, within this peer epoch.
    pub(crate) fn cancel_request(&mut self, s: &Store, request: &Request) {
        if !s.foreground || !s.kernel.online() || !s.active_session(request.core) {
            return;
        }
        let Some(job) = s
            .kernel
            .jobs
            .get(request)
            .filter(|j| j.phase == crate::Phase::Cancelled)
        else {
            return;
        };
        let Some(peer) = self
            .peers
            .get_mut(&request.core)
            .filter(|p| p.generation == s.generation && !p.dead && !p.wire.closed())
        else {
            return;
        };
        let now = Instant::now();
        for (&rpc, pending) in &mut peer.pending {
            if pending.request.as_ref() == Some(request)
                && pending.worker == job.actor
                && !pending.cancelling
                && pending.receipt.is_none()
                && now < pending.deadline
            {
                pending.cancelling = true;
                peer.wire.request_cancel(&pending.issued, rpc);
            }
        }
    }

    pub(crate) fn needs_pump(&self) -> bool {
        !self.peers.is_empty()
    }

    pub(crate) fn pump(&mut self, s: &Store) -> Result<bool> {
        let mut changed = false;
        let db = s.mcp_db();
        let mut retire = Vec::new();
        let mut failure = None;
        for (&core, p) in &mut self.peers {
            if !s.active_session(core) || !s.kernel.online() || p.generation != s.generation {
                p.dead = true;
            }
            if !p.dead {
                for _ in 0..32 {
                    let Some(incoming) = p.wire.poll() else {
                        break;
                    };
                    changed = true;
                    let applied = match incoming {
                        wire::Incoming::Frame(epoch, frame) => p.frame(epoch, frame),
                        wire::Incoming::Initialized(epoch)
                            if epoch == p.epoch && p.phase == Phase::AwaitingInitializedAck =>
                        {
                            p.reset_list()
                        }
                        wire::Incoming::Initialized(_) => Ok(()),
                    };
                    if let Err(e) = applied {
                        failure.get_or_insert(e);
                        p.dead = true;
                        break;
                    }
                }
                if p.wire.closed() || p.discovery.is_some_and(|(_, due)| Instant::now() >= due) {
                    p.dead = true;
                }
            }
            if p.dead {
                let replacement = (s.foreground
                    && s.active_session(core)
                    && s.kernel.online()
                    && p.generation == s.generation)
                    .then(|| p.wire.expired_route())
                    .flatten();
                retire.push((core, replacement));
                continue;
            }
            let mut settled = Vec::new();
            for (&rpc, pending) in &p.pending {
                let usable = !pending.cancelling
                    && Self::live(s, core, pending.worker)
                    && Instant::now() < pending.deadline;
                if let Some(r) = pending.receipt.as_ref().filter(|_| usable) {
                    db.execute("UPDATE mcp_stdio_calls SET status=5,receipt=?6 WHERE core=?1 AND id=?2 AND epoch=?3 AND generation=?4 AND rpc=?5 AND status=3",
                        params![core as i64,pending.id,p.epoch,p.generation,rpc,serde_json::to_string(r)?])?;
                } else if !usable {
                    db.execute("UPDATE mcp_stdio_calls SET status=4 WHERE core=?1 AND id=?2 AND epoch=?3 AND generation=?4 AND rpc=?5 AND status=3",
                        params![core as i64,pending.id,p.epoch,p.generation,rpc])?;
                } else {
                    continue;
                }
                settled.push(rpc);
                changed = true;
            }
            for rpc in settled {
                p.pending.remove(&rpc);
            }
        }
        for (core, replacement) in retire {
            self.disconnect(s, core)?;
            if let Some(route) = replacement
                && let Err(e) = self.connect_route(s, core, route)
            {
                failure.get_or_insert(e);
            }
            changed = true;
        }
        failure.map_or(Ok(changed), Err)
    }
}

pub(crate) fn application(s: &Store, core: Actor, id: u64) -> Result<Option<McpApplication>> {
    let Ok(key) = i64::try_from(id) else {
        return Ok(None);
    };
    s.mcp_db().query_row("SELECT worker,epoch,revision,name,arguments,reason,status,receipt FROM mcp_stdio_calls WHERE core=?1 AND id=?2",
        params![core as i64,key], |r| Ok((r.get::<_,i64>(0)? as Actor,r.get(1)?,r.get(2)?,r.get(3)?,
            r.get::<_,String>(4)?,r.get(5)?,r.get::<_,u8>(6)?,r.get::<_,Option<String>>(7)?))).optional()?
        .map(|(worker,epoch,revision,name,args,reason,status,receipt)| Ok(McpApplication { id,session:core,worker,epoch,revision,name,
            arguments:serde_json::from_str(&args)?, reason, status:match status {
                0=>McpCallStatus::Pending,1=>McpCallStatus::Approved,2=>McpCallStatus::Denied,
                3=>McpCallStatus::Issued,4=>McpCallStatus::Unknown,5=>McpCallStatus::Settled,
                _=>anyhow::bail!("Invalid stored MCP status"),
            },receipt:receipt.map(|r| serde_json::from_str(&r)).transpose()? })).transpose()
}

pub(crate) fn recover(db: &Connection) -> Result<()> {
    db.execute("UPDATE mcp_stdio_calls SET status=4 WHERE status=3", [])?;
    Ok(())
}

pub(crate) fn remove_worker(db: &Connection, core: Actor, worker: Actor) -> Result<()> {
    let key = params![core as i64, worker as i64];
    db.execute("DELETE FROM mcp_stdio_worker_grants WHERE id IN (SELECT id FROM mcp_stdio_calls WHERE core=?1 AND worker=?2)", key)?;
    db.execute(
        "UPDATE mcp_stdio_calls SET status=4 WHERE core=?1 AND worker=?2 AND status=3",
        key,
    )?;
    db.execute(
        "DELETE FROM mcp_stdio_calls WHERE core=?1 AND worker=?2 AND status IN (0,1,2)",
        key,
    )?;
    Ok(())
}

//! Bash command presentation and launch-scoped dispatch (DL.AgentTool.Bash).
use crate::{
    Request,
    agent_tool::{self, GithubCommand, McpCorrelation},
    github::{self, Github},
    kernel::{Call, Turn},
    mcp, runner, spawn_port,
    store::Store,
    web_fetch, web_search,
};
use anyhow::{Context, Result, ensure};
#[cfg(not(target_family = "wasm"))]
use daat_locus_bash::tool_port::{self, Reader};
use daat_locus_bash::tool_port::{Frame, Operation, PipeEnds, Reply};
use rusqlite::params;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::mpsc};
#[cfg(not(target_family = "wasm"))]
use std::{
    fs::{File, OpenOptions},
    path::Path,
};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS bash_tool_stages(
    core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL, parent TEXT NOT NULL,
    position INTEGER NOT NULL, alias TEXT NOT NULL, tool TEXT, arguments TEXT NOT NULL,
    result TEXT, error INTEGER NOT NULL DEFAULT 0, pipe_in TEXT, pipe_out TEXT,
    PRIMARY KEY(core,request,worker,parent,position)) WITHOUT ROWID;
    UPDATE bash_tool_stages SET result='null',error=1 WHERE result IS NULL;";

const GITHUB: &[(&str, &str, &str)] = &[
    (
        "read",
        github::read::TOOL,
        "Read repositories, files, issues and pull requests",
    ),
    (
        "search",
        github::search::ALIAS,
        "Search repositories, code, issues and pull requests",
    ),
    ("api", github::api::READ, "Read with REST or GraphQL"),
    (
        "write",
        github::write::ALIAS,
        "Write issues, comments, pull requests or GitHub API resources",
    ),
    (
        "clone",
        github::write::CLONE,
        "Clone a GitHub repository into the workspace",
    ),
];

const MCP_HELP: &str = "mcp status | reconnect | remove | add -\n\
    Configures the app-wide MCP server; add replaces the existing server.\n\
    Pass one JSON object on stdin to mcp add -:\n\
    {\"transport\":\"http\",\"endpoint\":\"https://example.com/mcp\",\"bearer\":\"…\",\"headers\":{\"X-API-Key\":\"…\"}}\n\
    {\"transport\":\"stdio\",\"program\":\"/absolute/host/program\",\"args\":[\"…\"],\"env\":{\"API_KEY\":\"…\"}}\n\
    bearer, headers, args and env are optional. Pass credentials from an input stream or file, not as literals in the Bash command. \
    stdio runs on the host. A saved configuration connects asynchronously; check mcp status and use a new Bash call to discover the new catalog.";

pub(crate) struct Catalog {
    pub mcp: Vec<mcp::WorkerOffer>,
    pub webfetch: bool,
    pub websearch: Option<web_search::ThirdParty>,
    pub mcp_config: bool,
    pub github: Vec<github::read::ReadTarget>,
    pub github_account: Option<String>,
    pub github_write: Option<github::write::Offer>,
    pub github_login: bool,
}

pub(crate) fn available(
    s: &Store,
    mcp: &mcp::Stdio,
    github: &Github,
    r: &Request,
    t: Turn,
) -> Result<Catalog> {
    let eligible = !r.children.is_empty();
    let websearch = s
        .config
        .execution_model(eligible)
        .and_then(|(provider, model)| {
            web_search::selection_for(&s.config.web_search, provider, model, eligible).command
        });
    Ok(Catalog {
        mcp: mcp.worker_offers(s, s.generation, r, t),
        webfetch: true,
        websearch,
        mcp_config: mcp.has_settings(),
        github: github.read_offers(s, r, t.actor)?,
        github_account: github.account_read_offer(s, r, t)?,
        github_write: github.write_offer(s, r, t)?,
        github_login: github.login_offer(s, r, t)?,
    })
}

pub(crate) fn offered(o: &Catalog) -> bool {
    !o.mcp.is_empty()
        || o.webfetch
        || o.websearch.is_some()
        || o.mcp_config
        || !o.github.is_empty()
        || o.github_account.is_some()
        || o.github_write.is_some()
        || o.github_login
}

struct Definition {
    alias: String,
    description: String,
    help: String,
    schema: Value,
    mcp: Option<mcp::WorkerOffer>,
}

fn command_part(name: &str) -> String {
    name.bytes()
        .take(88)
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'_' {
                b.to_ascii_lowercase() as char
            } else {
                '_'
            }
        })
        .collect()
}

fn definitions(offers: &mut Catalog) -> BTreeMap<String, Definition> {
    let mut all = BTreeMap::new();
    let github = agent_tool::command_definitions(offers);
    for &(op, alias, summary) in GITHUB {
        let definition = github.iter().find(|(name, _, _)| name == alias);
        if op == "clone"
            && !offers.github_login
            && !offers
                .github_write
                .as_ref()
                .is_some_and(|o| o.clone_root.is_some())
        {
            continue;
        }
        if offers.github_login || definition.is_some() {
            let schema = definition
                .map_or_else(|| json!({"type":"object"}), |(_, _, schema)| schema.clone());
            all.insert(
                format!("github {op}"),
                Definition {
                    alias: alias.into(),
                    description: summary.into(),
                    help: if offers.github_login {
                        github::login::MESSAGE.into()
                    } else {
                        definition
                            .map(|(_, text, _)| text.clone())
                            .unwrap_or_default()
                    },
                    schema,
                    mcp: None,
                },
            );
        }
    }
    for tool in std::mem::take(&mut offers.mcp) {
        let part = command_part(&tool.name);
        // The current backend owns one MCP connection per Session. The prefix
        // reserves the shell namespace; it isn't used as an authority identifier.
        let name = if part == tool.name {
            format!("mcp__{part}")
        } else {
            use sha2::Digest;
            let digest = sha2::Sha256::digest(tool.name.as_bytes());
            let suffix = digest[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>();
            format!("mcp__{part}-{suffix}")
        };
        all.insert(
            name.clone(),
            Definition {
                alias: name,
                description: tool.description.clone(),
                help: tool.description.clone(),
                schema: tool.schema.clone(),
                mcp: Some(tool),
            },
        );
    }
    all
}

fn catalog_names(definitions: &BTreeMap<String, Definition>, offers: &Catalog) -> Vec<String> {
    let mut names: Vec<String> = definitions
        .keys()
        .filter(|s| s.starts_with("mcp__"))
        .cloned()
        .collect();
    names.push("tools".into());
    if offers.webfetch {
        names.push(web_fetch::ALIAS.into());
    }
    if offers.websearch.is_some() {
        names.push(web_search::ALIAS.into());
    }
    if offers.mcp_config {
        names.push("mcp".into());
    }
    if definitions.keys().any(|s| s.starts_with("github ")) {
        names.push("github".into());
    }
    names
}

pub(crate) struct Port {
    #[cfg(not(target_family = "wasm"))]
    dir: tempfile::TempDir,
    #[cfg(not(target_family = "wasm"))]
    input: Reader,
    #[cfg(not(target_family = "wasm"))]
    output: File,
    #[cfg(target_family = "wasm")]
    wasm_port: crate::terminal::wasm_linux::WasmToolPort,
    full_visit: bool,
    #[cfg(not(target_family = "wasm"))]
    names: Vec<String>,
    request: Request,
    turn: Turn,
    generation: u64,
    parent: McpCorrelation,
    definitions: BTreeMap<String, Definition>,
    offers: Catalog,
    slots: BTreeMap<u64, usize>,
    pipes: PipeEnds,
    pending: BTreeMap<u64, Pending>,
}

enum Pending {
    Github(github::read::Pending),
    GithubWrite(mpsc::Receiver<(Value, bool)>),
    Mcp(McpCorrelation),
    Fetch(mpsc::Receiver<std::result::Result<Value, String>>),
    Search(mpsc::Receiver<std::result::Result<Value, String>>),
}

impl Port {
    pub(crate) fn new(
        s: &Store,
        call: &Call,
        turn: Turn,
        correlation: &McpCorrelation,
        mut offers: Catalog,
    ) -> Result<Self> {
        let definitions = definitions(&mut offers);
        let names = catalog_names(&definitions, &offers);
        #[cfg(not(target_family = "wasm"))]
        let (dir, input, output) = {
            let dir = tempfile::Builder::new().prefix("bash-tools-").tempdir_in(
                s.bash_port_dir()
                    .context("Private terminal storage is unavailable")?,
            )?;
            let req = dir.path().join(tool_port::REQUEST);
            File::create_new(&req)?;
            let input = Reader::new(File::open(req)?);
            let output = OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(dir.path().join(tool_port::RESPONSE))?;
            (dir, input, output)
        };
        #[cfg(target_family = "wasm")]
        let wasm_port = s
            .terminal
            .as_ref()
            .context("WASM terminal runtime is unavailable")?
            .open_tool_port(&names)?;
        Ok(Self {
            #[cfg(not(target_family = "wasm"))]
            dir,
            #[cfg(not(target_family = "wasm"))]
            input,
            #[cfg(not(target_family = "wasm"))]
            output,
            #[cfg(target_family = "wasm")]
            wasm_port,
            full_visit: false,
            #[cfg(not(target_family = "wasm"))]
            names,
            request: call.request.clone(),
            turn,
            generation: s.generation,
            parent: McpCorrelation {
                binding: correlation.binding.clone(),
                call_id: correlation.call_id.clone(),
            },
            definitions,
            offers,
            slots: BTreeMap::new(),
            pipes: PipeEnds::default(),
            pending: BTreeMap::new(),
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn path(&self) -> &Path {
        self.dir.path()
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn wasm_port(&self) -> &crate::terminal::wasm_linux::WasmToolPort {
        &self.wasm_port
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn names(&self) -> &[String] {
        &self.names
    }

    pub(crate) fn exact(&self, s: &Store) -> bool {
        self.generation == s.generation
            && s.kernel.online()
            && s.active_session(self.request.core)
            && s.kernel.owns(&self.request, self.turn)
            && crate::team::live(&s.kernel, &self.request, self.turn.actor)
            && s.kernel
                .jobs
                .get(&self.request)
                .is_some_and(|j| j.phase.live())
            && runner::terminal_lineage(&s.kernel, &self.request)
            && !s.kernel.superseded(&self.request)
    }

    fn child(&self, id: u64) -> McpCorrelation {
        McpCorrelation {
            binding: self.parent.binding.clone(),
            call_id: format!(
                "bash-{}-{}-{id}",
                self.parent.call_id.len(),
                self.parent.call_id
            ),
        }
    }

    fn begin(
        &mut self,
        s: &Store,
        id: u64,
        alias: &str,
        tool: Option<&str>,
        args: &Value,
    ) -> Result<()> {
        ensure!(!self.slots.contains_key(&id), "Duplicate tool command ID");
        let position = self.slots.len();
        s.mcp_db().execute("INSERT INTO bash_tool_stages(core,request,worker,parent,position,alias,tool,arguments,pipe_in,pipe_out) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![self.request.core, serde_json::to_string(&self.request)?, self.turn.actor, self.parent.call_id, position, alias, tool, args.to_string(), self.pipes.input.take(), self.pipes.output.take()])?;
        self.slots.insert(id, position);
        Ok(())
    }

    fn settle(&self, s: &Store, id: u64, result: &Value, error: bool) -> Result<()> {
        if let Some(&stage) = self.slots.get(&id) {
            s.mcp_db().execute("UPDATE bash_tool_stages SET result=?6,error=?7 WHERE (core,request,worker,parent,position)=(?1,?2,?3,?4,?5) AND result IS NULL",
                params![self.request.core, serde_json::to_string(&self.request)?, self.turn.actor, self.parent.call_id, stage, result.to_string(), error])?;
        }
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<Frame>> {
        #[cfg(not(target_family = "wasm"))]
        {
            Ok(self.input.next()?)
        }
        #[cfg(target_family = "wasm")]
        {
            self.wasm_port.next_frame()
        }
    }

    fn reply(&mut self, id: u64, text: String, error: bool) -> Result<()> {
        let reply = Reply {
            id,
            status: i32::from(error),
            text,
        };
        #[cfg(not(target_family = "wasm"))]
        {
            Ok(tool_port::append(&mut self.output, &reply)?)
        }
        #[cfg(target_family = "wasm")]
        {
            self.wasm_port.send_reply(&reply)
        }
    }

    fn result(&mut self, s: &Store, id: u64, value: Value, error: bool) -> Result<()> {
        self.settle(s, id, &value, error)?;
        self.reply(id, value.to_string(), error)
    }

    pub(crate) fn finish(&self, s: &Store) -> Result<()> {
        s.mcp_db().execute("UPDATE bash_tool_stages SET result='null',error=1 WHERE (core,request,worker,parent)=(?1,?2,?3,?4) AND result IS NULL",
            params![self.request.core, serde_json::to_string(&self.request)?, self.turn.actor, self.parent.call_id])?;
        Ok(())
    }

    pub(crate) fn pump(
        &mut self,
        s: &Store,
        mcp: &mut mcp::Stdio,
        github: &mut Github,
        running: bool,
    ) -> Result<bool> {
        let mut changed = false;
        self.full_visit = true;
        for _ in 0..32 {
            let Some(Frame {
                id,
                pipes,
                operation,
            }) = self.next_frame()?
            else {
                self.full_visit = false;
                break;
            };
            changed = true;
            self.pipes = pipes;
            match operation {
                Operation::Invoke { name, argv, input } => {
                    if !running || self.slots.contains_key(&id) {
                        continue;
                    }
                    if let Err(error) =
                        self.invoke(s, mcp, github, id, &name, &argv, input.as_deref())
                    {
                        if !self.slots.contains_key(&id) {
                            let key = if name == "github" {
                                format!("github {}", argv.first().map_or("--help", String::as_str))
                            } else {
                                name.clone()
                            };
                            let (alias, tool) = self
                                .definitions
                                .get(&key)
                                .map(|def| {
                                    (def.alias.clone(), def.mcp.as_ref().map(|o| o.name.clone()))
                                })
                                .unwrap_or_else(|| {
                                    let alias = if name == web_fetch::ALIAS {
                                        web_fetch::ALIAS.into()
                                    } else if name == web_search::ALIAS {
                                        web_search::ALIAS.into()
                                    } else {
                                        "bash".into()
                                    };
                                    (alias, None)
                                });
                            self.begin(
                                s,
                                id,
                                &alias,
                                tool.as_deref(),
                                &json!({"cmd":key.chars().take(128).collect::<String>()}),
                            )?;
                        }
                        self.result(
                            s,
                            id,
                            json!({"executed":false,"error":error.to_string()}),
                            true,
                        )?;
                    }
                }
                Operation::Start { name, argv } if !self.slots.contains_key(&id) => {
                    let cmd = std::iter::once(name.as_str())
                        .chain(argv.iter().map(String::as_str))
                        .collect::<Vec<_>>()
                        .join(" ");
                    self.begin(s, id, "bash", None, &json!({"cmd":cmd}))?;
                }
                Operation::Finish { status } if !self.pending.contains_key(&id) => {
                    self.settle(s, id, &json!({"exit_code":status}), false)?;
                }
                _ => (),
            }
        }
        for id in self.pending.keys().copied().collect::<Vec<_>>() {
            let outcome = match &self.pending[&id] {
                Pending::Github(pending) => match pending.receiver.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => None,
                    value => {
                        let value = value.ok().flatten();
                        github.settle_read(
                            s,
                            &self.request,
                            self.turn,
                            self.generation,
                            pending,
                            value.as_deref(),
                        )?;
                        github::read::command_receipt(
                            s.mcp_db(),
                            &self.request,
                            self.turn.actor,
                            pending,
                        )?
                        .map(|r| (r.result, r.error))
                        .or(Some((
                            json!({"error":"GitHub response is unavailable"}),
                            true,
                        )))
                    }
                },
                Pending::Mcp(correlation) => {
                    mcp::command_receipt(s, &self.request, self.turn.actor, correlation)?
                }
                Pending::GithubWrite(rx) => match rx.try_recv() {
                    Ok(result) => Some(result),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => Some(github::write::unknown(None)),
                },
                Pending::Fetch(rx) => match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => None,
                    Ok(Ok(value)) => Some((value, false)),
                    Ok(Err(error)) => Some((json!({"error": error}), true)),
                    Err(mpsc::TryRecvError::Disconnected) => Some((
                        json!({"error": "Web fetch worker stopped before returning a result"}),
                        true,
                    )),
                },
                Pending::Search(rx) => match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => None,
                    Ok(Ok(value)) => Some((value, false)),
                    Ok(Err(error)) => Some((json!({"error": error}), true)),
                    Err(mpsc::TryRecvError::Disconnected) => Some((
                        json!({"error": "Web search worker stopped before returning a result"}),
                        true,
                    )),
                },
            };
            if let Some((value, error)) = outcome {
                self.pending.remove(&id);
                self.result(s, id, value, error)?;
                changed = true;
            }
        }
        Ok(changed)
    }

    pub(crate) fn awaiting(&self) -> bool {
        self.full_visit || !self.pending.is_empty()
    }

    pub(crate) fn blocks_inference(&self, request: &Request, running: bool) -> bool {
        self.request == *request && !running && self.awaiting()
    }

    fn invoke(
        &mut self,
        s: &Store,
        mcp: &mut mcp::Stdio,
        github: &mut Github,
        id: u64,
        name: &str,
        mut argv: &[String],
        input: Option<&str>,
    ) -> Result<()> {
        if name == web_fetch::ALIAS && self.offers.webfetch {
            if argv.is_empty() || argv == ["--help"] {
                self.begin(
                    s,
                    id,
                    web_fetch::ALIAS,
                    None,
                    &json!({"cmd":"webfetch --help"}),
                )?;
                self.settle(s, id, &json!({"output":web_fetch::HELP}), false)?;
                return self.reply(id, web_fetch::HELP.into(), false);
            }
            let request = web_fetch::parse_args(argv, input)?;
            let arguments = request.json();
            self.begin(s, id, web_fetch::ALIAS, None, &arguments)?;
            let (tx, rx) = mpsc::channel();
            spawn_port::spawn_future("dl-webfetch", async move {
                let _ = tx.send(web_fetch::run_async(request).await);
            })?;
            self.pending.insert(id, Pending::Fetch(rx));
            return Ok(());
        }
        if name == web_search::ALIAS
            && let Some(provider) = self.offers.websearch
        {
            if argv.is_empty() || argv == ["--help"] {
                self.begin(
                    s,
                    id,
                    web_search::ALIAS,
                    None,
                    &json!({"cmd": "websearch --help"}),
                )?;
                self.settle(s, id, &json!({"output": web_search::HELP}), false)?;
                return self.reply(id, web_search::HELP.into(), false);
            }
            let query = web_search::parse_query(argv)?;
            let key = web_search::configured_key(&s.config.web_search, provider);
            self.begin(
                s,
                id,
                web_search::ALIAS,
                None,
                &json!({"query": query, "provider": provider.id()}),
            )?;
            let (tx, rx) = mpsc::channel();
            spawn_port::spawn_future("dl-websearch", async move {
                let _ = tx.send(web_search::run_async(provider, key, query).await);
            })?;
            self.pending.insert(id, Pending::Search(rx));
            return Ok(());
        }
        if name == "tools" {
            let result = self.search(argv)?;
            self.begin(
                s,
                id,
                "bash",
                None,
                &json!({"cmd":format!("tools {}", argv.join(" "))}),
            )?;
            return self.result(s, id, result, false);
        }
        if name == "mcp" && self.offers.mcp_config {
            let op = match argv.first().map(String::as_str) {
                Some(op @ ("status" | "add" | "remove" | "reconnect")) => op,
                _ => "--help",
            };
            self.begin(s, id, "bash", None, &json!({"cmd":format!("mcp {op}")}))?;
            if argv.is_empty() || argv == ["--help"] {
                self.settle(s, id, &json!({"output":MCP_HELP}), false)?;
                return self.reply(id, MCP_HELP.into(), false);
            }
            let result = mcp.config_command(s, self.request.core, argv, input)?;
            return self.result(s, id, result, false);
        }
        let key = if name == "github" {
            if argv.is_empty() || argv == ["--help"] {
                self.begin(s, id, "bash", None, &json!({"cmd":"github --help"}))?;
                return self.result(s, id, json!({"commands":self.definitions.keys().filter(|x| x.starts_with("github ")).collect::<Vec<_>>()}), false);
            }
            let op = argv[0].as_str();
            argv = &argv[1..];
            format!("github {op}")
        } else {
            name.to_owned()
        };
        let definition = self
            .definitions
            .get(&key)
            .context("Unknown or unavailable tool command")?;
        if argv == ["--help"] {
            let help = format!(
                "Usage: {key} [JSON | -]\n{}\nPass - to read a JSON object from stdin. Unknown argument fields are ignored.\n{}",
                definition.help,
                serde_json::to_string_pretty(&definition.schema)?
            );
            self.begin(s, id, "bash", None, &json!({"cmd":format!("{key} --help")}))?;
            self.settle(s, id, &json!({"output":help}), false)?;
            return self.reply(id, help, false);
        }
        let raw = match argv {
            [] => "{}",
            [word] if word == "-" => input.context("Missing stdin")?,
            [word] => word,
            _ => anyhow::bail!("Expected one JSON object or -; run --help"),
        };
        let args = serde_json::from_str::<agent_tool::StrictValue>(raw)?.0;
        ensure!(args.is_object(), "Tool input must be a JSON object");
        let alias = definition.alias.clone();
        let correlation = self.child(id);
        if let Some(offer) = &definition.mcp {
            let offer = offer.clone();
            self.begin(s, id, &alias, Some(&offer.name), &args)?;
            ensure!(
                mcp.issue_command(
                    s,
                    self.generation,
                    &self.request,
                    self.turn,
                    &offer,
                    &correlation,
                    args
                )?,
                "MCP catalog changed, arguments were invalid, or the transport is unavailable"
            );
            self.pending.insert(id, Pending::Mcp(correlation));
            return Ok(());
        }
        self.begin(s, id, &alias, None, &args)?;
        if self.offers.github_login {
            ensure!(
                github.login_required(self.request.core),
                "GitHub connection changed; start a new Bash call"
            );
        }
        let t = self.turn;
        let g = self.generation;
        let r = &self.request;
        let pending = match agent_tool::parse_command(&alias, args, correlation, &self.offers)? {
            GithubCommand::Read(selection) => github.begin_read(s, r, t, g, &selection)?,
            GithubCommand::Api(selection) => github.begin_api_read(s, r, t, g, &selection)?,
            GithubCommand::Search(selection) => github.begin_search(s, r, t, g, &selection)?,
            GithubCommand::Login(selection) => {
                let _ = github.record_login_required(s, r, t, g, &selection)?;
                return self.result(
                    s,
                    id,
                    json!({"code":"github_login_required","message":github::login::MESSAGE}),
                    true,
                );
            }
            GithubCommand::Write(selection) => {
                let pending = github.begin_write(s, r, t, g, selection)?;
                self.pending.insert(id, Pending::GithubWrite(pending));
                return Ok(());
            }
        }
        .context("GitHub tool is unavailable for this request")?;
        self.pending.insert(id, Pending::Github(pending));
        Ok(())
    }

    fn search(&self, argv: &[String]) -> Result<Value> {
        if argv == ["--help"] || argv.is_empty() {
            return Ok(json!({"usage":"tools search [--offset N] [query]"}));
        }
        ensure!(argv[0] == "search", "Use tools search");
        let (offset, query) = match &argv[1..] {
            [flag, n, query] if flag == "--offset" => (n.parse::<usize>()?, query.as_str()),
            [flag, n] if flag == "--offset" => (n.parse::<usize>()?, ""),
            [query] => (0, query.as_str()),
            [] => (0, ""),
            _ => anyhow::bail!("Use tools search [--offset N] [query]"),
        };
        let query = query.to_lowercase();
        let mut hits = self
            .definitions
            .iter()
            .map(|(name, def)| (name.as_str(), def.description.as_str()))
            .chain(self.offers.webfetch.then_some((
                web_fetch::ALIAS,
                "Fetch an http(s) URL as Markdown, text, or raw HTML",
            )))
            .chain(self.offers.websearch.is_some().then_some((
                web_search::ALIAS,
                "Search the web with the configured search provider",
            )))
            .chain(self.offers.mcp_config.then_some((
                "mcp",
                "Add, configure, reconnect or remove the app-wide MCP server",
            )))
            .filter(|(name, description)| {
                let text = format!("{name} {description}").to_lowercase();
                query.split_whitespace().all(|word| text.contains(word))
            })
            .skip(offset);
        let items: Vec<Value> = hits.by_ref().take(10).map(|(name, description)| json!({"command":name,"description":description.chars().take(180).collect::<String>()})).collect();
        Ok(
            json!({"items":items,"next_offset":hits.next().map(|_| offset.saturating_add(items.len()))}),
        )
    }
}

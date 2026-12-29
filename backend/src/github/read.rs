//! Worker reads over the built-in GitHub adapter. Repository reads and account
//! search share the same durable allowance (AgentGithubRead.ReadScope).
use super::{Binding, Github, Route, decode, live, positive, search};
use crate::{
    Actor, Request,
    agent_tool::McpCorrelation,
    http_port::{self, HttpRequest, HttpResponseHead, RedirectPolicy},
    kernel::Turn,
    mcp::WorkerReceipt,
    spawn_port::{self, PlatformSend},
    store::Store,
    time_port::Duration,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Arc, mpsc};

// Retired attestation calls cannot be replayed. Settle only their old pending
// rows as failures so their original Provider correlations can still resume.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS github_worker_reads(
 core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL,
 seq INTEGER NOT NULL, generation INTEGER NOT NULL, turn TEXT NOT NULL,
  scope TEXT NOT NULL, correlation TEXT NOT NULL, result TEXT,
  PRIMARY KEY(core,request,worker,seq), UNIQUE(core,request,worker,correlation)) WITHOUT ROWID;
 UPDATE github_worker_reads SET result='null'
 WHERE result IS NULL
   AND CASE WHEN json_valid(scope) THEN json_type(scope,'$.attestation') IS NOT NULL ELSE 0 END;
 DROP TABLE IF EXISTS github_worker_read_grants;";
const REVISION: u64 = 1;
pub(super) const MAX_OUTPUT: usize = 16384;
const PAGE_SIZE: usize = 20;
const MAX_PATH: usize = 1024;
const MAX_REF: usize = 255;
const DIRECTORY_LIMIT: usize = 1000;
const FILE_PAGE_BYTES: usize = 6000;
pub(super) const LIST_TEXT: usize = 240;
pub(super) const LIST_SMALL_TEXT: usize = 96;
pub(super) const JSON: &str = "application/vnd.github+json";
pub(crate) const TOOL: &str = "github_read";
const LEGACY_ATTESTATION_ALIAS: &str = "dl_github_verify_attestation";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubReadOperation {
    Pull,
    Diff,
    Reviews,
    Checks,
    Issue,
    Issues,
    Repository,
    Pulls,
    IssueComments,
    PullComments,
    Files,
    Contents,
    Branches,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubReadState {
    All,
    Open,
    Closed,
}

impl GithubReadState {
    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubReadScope {
    pub connection: u64,
    pub instance: u64,
    pub repository: u64,
    #[serde(default, alias = "pull", skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    pub operation: GithubReadOperation,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<GithubReadState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
}

impl GithubReadScope {
    fn valid(&self) -> bool {
        use GithubReadOperation::*;
        let op = self.operation;
        let number = if matches!(op, Issues | Repository | Pulls | Contents | Branches) {
            self.number.is_none()
        } else {
            self.number.is_some_and(bounded_id)
        };
        self.revision == REVISION
            && number
            && [self.connection, self.instance, self.repository]
                .into_iter()
                .all(bounded_id)
            && self.page.is_none_or(|p| {
                bounded_id(p)
                    && matches!(
                        op,
                        Issues
                            | Pulls
                            | Reviews
                            | Checks
                            | IssueComments
                            | PullComments
                            | Files
                            | Contents
                            | Branches
                    )
            })
            && (self.state.is_none() || matches!(op, Issues | Pulls))
            && if op == Contents {
                relative_path(self.path.as_deref().unwrap_or_default())
                    && self.git_ref.as_ref().is_none_or(|s| {
                        (1..=MAX_REF).contains(&s.len()) && s.bytes().all(|b| b > 31 && b != 127)
                    })
            } else {
                self.path.is_none() && self.git_ref.is_none()
            }
    }

    fn matches(&self, b: &Binding) -> bool {
        self.valid()
            && (self.connection, self.instance, self.repository)
                == (b.connection, b.instance, b.repository)
    }
}

pub(super) fn bounded_id(n: u64) -> bool {
    (1..=i64::MAX as u64).contains(&n)
}

fn relative_path(s: &str) -> bool {
    s.is_empty()
        || (s.len() <= MAX_PATH
            && s.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b > 31 && b != 127 && b != b'\\' && b != b'%')
            }))
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub scope: GithubReadScope,
    pub correlation: McpCorrelation,
    pub named: Option<(String, String)>,
}

#[derive(Debug)]
pub(crate) struct ApiSelection {
    pub request: super::api::GithubApiRequest,
    pub epoch: String,
    pub correlation: McpCorrelation,
}

/// One repository connected to the Session, offered for reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ReadTarget {
    pub connection: u64,
    pub instance: u64,
    pub repository: u64,
}

impl ReadTarget {
    pub(crate) fn admits(self, scope: &GithubReadScope) -> bool {
        scope.valid()
            && (self.connection, self.instance, self.repository)
                == (scope.connection, scope.instance, scope.repository)
    }
}

pub(crate) fn schema(targets: &[ReadTarget]) -> Value {
    let field = |get: fn(&ReadTarget) -> u64| {
        let choices: std::collections::BTreeSet<_> = targets.iter().map(get).collect();
        json!({"type":"integer","enum":choices})
    };
    json!({"type":"object","additionalProperties":true,
         "required":["connection","instance","repository","operation","revision"],"properties":{
        "connection":field(|s|s.connection),"instance":field(|s|s.instance),"repository":field(|s|s.repository),
         "number":{"type":"integer","minimum":1,"maximum":i64::MAX},
         "operation":{"type":"string","enum":["pull","diff","reviews","checks","issue","issues","repository","pulls","issue_comments","pull_comments","files","contents","branches"]},
         "page":{"type":"integer","minimum":1,"maximum":i64::MAX},
         "state":{"type":"string","enum":["all","open","closed"]},
         "path":{"type":"string","maxLength":MAX_PATH},
         "ref":{"type":"string","minLength":1,"maxLength":MAX_REF},
        "revision":{"type":"integer","enum":[REVISION]}}})
}

pub(crate) fn read_args(mut args: Value) -> Result<GithubReadScope> {
    crate::agent_tool::retain_fields(
        &mut args,
        &[
            "connection",
            "instance",
            "repository",
            "operation",
            "revision",
            "number",
            "pull",
            "page",
            "state",
            "path",
            "ref",
        ],
    )?;
    Ok(serde_json::from_value(args)?)
}

pub(crate) fn account_schema() -> Value {
    let mut value = schema(&[]);
    let props = value["properties"].as_object_mut().unwrap();
    for key in ["connection", "instance", "revision"] {
        props.remove(key);
    }
    props.insert(
        "repository".into(),
        json!({"type":"string","description":"GitHub owner/repo"}),
    );
    value["required"] = json!(["operation", "repository"]);
    value
}

pub(crate) fn account_args(mut args: Value) -> Result<(String, GithubReadScope)> {
    let slug = args["repository"]
        .as_str()
        .filter(|s| super::valid_slug(s))
        .context("Expected GitHub owner/repo")?
        .to_owned();
    let props = args
        .as_object_mut()
        .context("Expected GitHub read arguments")?;
    ensure!(
        !["connection", "instance", "revision", "pull"]
            .iter()
            .any(|k| props.contains_key(*k)),
        "Unexpected GitHub read argument"
    );
    for (key, value) in [
        ("connection", 1),
        ("instance", 1),
        ("repository", 1),
        ("revision", REVISION),
    ] {
        props.insert(key.into(), json!(value));
    }
    let scope = read_args(args)?;
    ensure!(scope.valid(), "Invalid GitHub read arguments");
    Ok((slug, scope))
}

impl Github {
    pub(crate) fn account_read_offer(
        &self,
        s: &Store,
        r: &Request,
        turn: Turn,
    ) -> Result<Option<String>> {
        let Some(account) = &self.account else {
            return Ok(None);
        };
        Ok(
            if current(s, r, turn, s.generation) && s.idle_task_source(r)?.is_none() {
                Some(account.epoch.clone())
            } else {
                None
            },
        )
    }
    fn read_route(&self, core: Actor, scope: &GithubReadScope) -> Option<&Route> {
        self.routes
            .get(&(core, scope.connection))
            .filter(|r| scope.matches(&r.binding))
    }

    pub(crate) fn read_offers(
        &self,
        _s: &Store,
        r: &Request,
        _worker: Actor,
    ) -> Result<Vec<ReadTarget>> {
        let mut targets = Vec::new();
        for ((core, _), route) in &self.routes {
            if *core == r.core {
                let b = &route.binding;
                targets.push(ReadTarget {
                    connection: b.connection,
                    instance: b.instance,
                    repository: b.repository,
                });
            }
        }
        Ok(targets)
    }

    pub(crate) fn begin_read(
        &self,
        s: &Store,
        r: &Request,
        turn: Turn,
        generation: u64,
        selected: &Selection,
    ) -> Result<Option<Pending>> {
        if !current(s, r, turn, generation) || s.idle_task_source(r)?.is_some() {
            return Ok(None);
        }
        let (api, auth, route) = if let Some((_, epoch)) = &selected.named {
            let Some(account) = self.account.as_ref().filter(|a| a.epoch == *epoch) else {
                return Ok(None);
            };
            (
                url::Url::parse(super::PUBLIC_API)?,
                Some(account.token.clone()),
                ReadFence::Account(epoch.clone()),
            )
        } else {
            let Some(route) = self.read_route(r.core, &selected.scope) else {
                return Ok(None);
            };
            (
                route.binding.api.clone(),
                route.token.clone(),
                ReadFence::Binding(selected.scope.clone(), route.identity.clone()),
            )
        };
        let mut args = serde_json::to_value(&selected.scope)?;
        if let Some((slug, _)) = &selected.named {
            let props = args.as_object_mut().unwrap();
            for key in ["connection", "instance", "revision"] {
                props.remove(key);
            }
            props.insert("repository".into(), json!(slug));
        }
        let mut queried = selected.scope.clone();
        let slug = selected.named.as_ref().map(|(slug, _)| slug.clone());
        start_read(
            s,
            r,
            turn,
            generation,
            args,
            &selected.correlation,
            route,
            async move {
                if let Some(slug) = slug {
                    queried.repository = super::resolve_slug(
                        auth.as_ref().context("GitHub account is unavailable")?,
                        &slug,
                    )
                    .await?;
                }
                fetch(api, auth, queried).await
            },
        )
    }

    pub(crate) fn begin_api_read(
        &self,
        s: &Store,
        r: &Request,
        turn: Turn,
        generation: u64,
        selected: &ApiSelection,
    ) -> Result<Option<Pending>> {
        if !current(s, r, turn, generation) || s.idle_task_source(r)?.is_some() {
            return Ok(None);
        }
        let Some(account) = self.account.as_ref().filter(|a| a.epoch == selected.epoch) else {
            return Ok(None);
        };
        let request = selected.request.clone();
        request.admits(true)?;
        let auth = account.token.clone();
        start_read(
            s,
            r,
            turn,
            generation,
            json!({"api":request}),
            &selected.correlation,
            ReadFence::Account(account.epoch.clone()),
            async move {
                let result = request
                    .execute(&auth, true)
                    .await?
                    .context("GitHub API response unavailable")?;
                Ok(serde_json::to_string(&result)?)
            },
        )
    }

    pub(crate) fn begin_search(
        &self,
        s: &Store,
        r: &Request,
        turn: Turn,
        generation: u64,
        selected: &search::Selection,
    ) -> Result<Option<Pending>> {
        if !current(s, r, turn, generation)
            || s.idle_task_source(r)?.is_some()
            || !selected.query.valid()
        {
            return Ok(None);
        }
        let Some(account) = self.account.as_ref().filter(|a| a.epoch == selected.epoch) else {
            return Ok(None);
        };
        let query = selected.query.clone();
        let token = account.token.clone();
        start_read(
            s,
            r,
            turn,
            generation,
            json!({"search":query,"epoch":account.epoch}),
            &selected.correlation,
            ReadFence::Account(account.epoch.clone()),
            async move { search::fetch(token, query).await },
        )
    }
}

fn start_read(
    s: &Store,
    r: &Request,
    turn: Turn,
    generation: u64,
    args: Value,
    correlation: &McpCorrelation,
    route: ReadFence,
    fetch: impl std::future::Future<Output = Result<String>> + PlatformSend + 'static,
) -> Result<Option<Pending>> {
    let db = s.mcp_db();
    let request = serde_json::to_string(r)?;
    let scope = serde_json::to_string(&args)?;
    let correlation = serde_json::to_string(correlation)?;
    let tx = db.unchecked_transaction()?;
    let seq = read_count(&tx, r, turn.actor)?;
    let source = serde_json::to_string(&turn)?;
    if tx.execute("INSERT INTO github_worker_reads VALUES (?1,?2,?3,?4,?5,?6,?7,?8,NULL) ON CONFLICT DO NOTHING",
            params![r.core,request,turn.actor,seq,generation,source,scope,correlation])? != 1 { return Ok(None); }
    tx.commit()?;
    let (sender, receiver) = mpsc::channel();
    // A failed spawn disconnects the receiver and is recorded as failed.
    let _ = spawn_port::spawn_future("dl-github-read", async move {
        let _ = sender.send(fetch.await.ok());
    });
    Ok(Some(Pending {
        seq,
        scope,
        correlation,
        route,
        receiver,
    }))
}

impl Github {
    pub(crate) fn settle_read(
        &self,
        s: &Store,
        r: &Request,
        turn: Turn,
        generation: u64,
        pending: &Pending,
        result: Option<&str>,
    ) -> Result<()> {
        let current_route = match &pending.route {
            ReadFence::Account(epoch) => self.account.as_ref().is_some_and(|a| a.epoch == *epoch),
            ReadFence::Binding(scope, identity) => self
                .read_route(r.core, scope)
                .is_some_and(|route| Arc::ptr_eq(&route.identity, identity)),
        };
        if !current(s, r, turn, generation)
            || !current_route
            || result.is_some_and(|text| !(1..=MAX_OUTPUT).contains(&text.len()))
        {
            return Ok(());
        }
        let tx = s.mcp_db().unchecked_transaction()?;
        tx.execute("UPDATE github_worker_reads SET result=?1 WHERE (core,request,worker,seq,generation,turn,scope,correlation)=(?2,?3,?4,?5,?6,?7,?8,?9) AND result IS NULL",
            params![serde_json::to_string(&result)?,r.core,serde_json::to_string(r)?,turn.actor,pending.seq,generation,serde_json::to_string(&turn)?,pending.scope,pending.correlation])?;
        tx.commit()?;
        Ok(())
    }
}

pub(crate) struct Pending {
    seq: u64,
    correlation: String,
    scope: String,
    route: ReadFence,
    pub receiver: mpsc::Receiver<Option<String>>,
}

enum ReadFence {
    Account(String),
    Binding(GithubReadScope, Arc<()>),
}

fn current(s: &Store, r: &Request, turn: Turn, generation: u64) -> bool {
    live(s, r.core)
        && s.generation == generation
        && !r.children.is_empty()
        && s.kernel.owns(r, turn)
        && crate::team::live(&s.kernel, r, turn.actor)
        && crate::runner::terminal_lineage(&s.kernel, r)
}

fn read_count(db: &Connection, r: &Request, worker: Actor) -> Result<u64> {
    Ok(db.query_row(
        "SELECT count(*) FROM github_worker_reads WHERE (core,request,worker)=(?1,?2,?3)",
        params![r.core, serde_json::to_string(r)?, worker],
        |row| row.get(0),
    )?)
}

pub(crate) fn history(
    db: &Connection,
    r: &Request,
    worker: Actor,
) -> Result<Option<Vec<WorkerReceipt>>> {
    history_matching(db, r, worker, None)
}

pub(crate) fn command_receipt(
    db: &Connection,
    r: &Request,
    worker: Actor,
    pending: &Pending,
) -> Result<Option<WorkerReceipt>> {
    Ok(
        history_matching(db, r, worker, Some(&pending.correlation))?
            .and_then(|mut rows| rows.pop()),
    )
}

fn history_matching(
    db: &Connection,
    r: &Request,
    worker: Actor,
    correlation: Option<&str>,
) -> Result<Option<Vec<WorkerReceipt>>> {
    let mut q = db.prepare_cached("SELECT scope,correlation,result FROM github_worker_reads WHERE (core,request,worker)=(?1,?2,?3) AND (?4 IS NULL OR correlation=?4) ORDER BY seq")?;
    let mut rows = q.query(params![
        r.core,
        serde_json::to_string(r)?,
        worker,
        correlation
    ])?;
    let mut history = Vec::new();
    while let Some(row) = rows.next()? {
        let scope: String = row.get(0)?;
        let Some(value) = row.get::<_, Option<String>>(2)? else {
            return Ok(None);
        };
        let text: Option<String> = serde_json::from_str(&value)?;
        if text
            .as_ref()
            .is_some_and(|s| !(1..=MAX_OUTPUT).contains(&s.len()))
        {
            return Ok(None);
        }
        let scope: Value = serde_json::from_str(&scope)?;
        let (alias, arguments, result, error) = if let Some(arguments) = scope.get("api") {
            let result = text
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()?
                .unwrap_or_else(|| json!({"code":"github_api_unavailable"}));
            let error = !result["status"]
                .as_u64()
                .is_some_and(|s| (200..300).contains(&s))
                || result["body"]["errors"]
                    .as_array()
                    .is_some_and(|e| !e.is_empty());
            (super::api::READ, arguments.clone(), result, error)
        } else if let Some(arguments) = scope.get("search") {
            let result = text
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()?
                .unwrap_or_else(|| json!({"code":"github_search_unavailable"}));
            (search::ALIAS, arguments.clone(), result, text.is_none())
        } else if let Some(arguments) = scope.get("attestation") {
            let result = text
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()?
                .unwrap_or_else(|| json!({"status":"verifier_unavailable"}));
            let error = result["status"] != "verified";
            (LEGACY_ATTESTATION_ALIAS, arguments.clone(), result, error)
        } else {
            (TOOL, scope, json!({"text":text}), text.is_none())
        };
        history.push(WorkerReceipt {
            alias: alias.into(),
            correlation: serde_json::from_str(&row.get::<_, String>(1)?)?,
            arguments,
            error,
            result,
        });
    }
    Ok(Some(history))
}

pub(super) struct ReadClient {
    api: url::Url,
    token: Option<String>,
}

impl ReadClient {
    pub(super) fn new(api: url::Url, token: Option<String>) -> Self {
        Self { api, token }
    }

    pub(super) async fn get(
        &self,
        url: &url::Url,
        accept: &str,
        page: Option<u64>,
    ) -> Result<(Vec<u8>, Option<u64>)> {
        let mut req = HttpRequest::get(url.as_str())
            .https_only(true)
            .redirects(RedirectPolicy::None)
            .global_timeout(Duration::from_secs(15))
            .max_body_bytes(super::MAX_PAYLOAD)
            .header("accept", accept)
            .header("user-agent", "Daat-Locus-GitHub-Read");
        if let Some(auth) = &self.token {
            req = req.header("authorization", auth);
        }
        let (head, body) = http_port::send_bytes(req).await?;
        ensure!(head.status == 200, "GitHub returned no read result");
        let next = match page {
            Some(n) => next_page(&head, url, n)?,
            None => None,
        };
        Ok((body, next))
    }

    async fn json(&self, path: &str) -> Result<Value> {
        decode(&self.get(&self.api.join(path)?, JSON, None).await?.0)
    }

    async fn page(
        &self,
        path: &str,
        page: u64,
        state: Option<GithubReadState>,
    ) -> Result<(Value, Option<u64>)> {
        let mut url = self.api.join(path)?;
        url.query_pairs_mut()
            .append_pair("page", &page.to_string())
            .append_pair("per_page", &PAGE_SIZE.to_string());
        if let Some(state) = state {
            url.query_pairs_mut().append_pair("state", state.as_str());
        }
        let (bytes, next) = self.get(&url, JSON, Some(page)).await?;
        Ok((decode(&bytes)?, next))
    }
}

// GitHub can use canonical names instead of numeric repository paths in Link.
// An advertised URL supplies only a page number; it is never requested.
fn next_page(head: &HttpResponseHead, url: &url::Url, page: u64) -> Result<Option<u64>> {
    let mut next = None;
    for (_, line) in head
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("link"))
    {
        for entry in line.split(',') {
            let Some((target, relation)) = entry.trim().split_once('>') else {
                continue;
            };
            if relation.trim() != "; rel=\"next\"" {
                continue;
            }
            let link = url::Url::parse(
                target
                    .strip_prefix('<')
                    .context("Invalid GitHub next page link")?,
            )?;
            let mut pages = link.query_pairs().filter(|(k, _)| k == "page");
            let (_, value) = pages.next().context("Missing GitHub next page number")?;
            let number: u64 = value.parse()?;
            ensure!(
                next.is_none()
                    && link.origin() == url.origin()
                    && link.username().is_empty()
                    && link.password().is_none()
                    && link.fragment().is_none()
                    && pages.next().is_none()
                    && bounded_id(number)
                    && page.checked_add(1) == Some(number),
                "Invalid GitHub next page"
            );
            next = Some(number);
        }
    }
    Ok(next)
}

fn page_rows(value: &Value) -> Result<&[Value]> {
    let rows = value.as_array().context("Invalid GitHub page")?;
    ensure!(rows.len() <= PAGE_SIZE, "GitHub page exceeded its limit");
    Ok(rows)
}

fn excerpt(text: &str, limit: usize) -> String {
    let mut text = visible_text(text);
    text.truncate(text.floor_char_boundary(limit));
    text
}

fn visible_text(text: &str) -> String {
    text.chars()
        .filter(|&c| c >= ' ' || matches!(c, '\n' | '\r' | '\t'))
        .collect()
}

fn window_start(page: u64, stride: usize, len: usize) -> usize {
    page.saturating_sub(1)
        .saturating_mul(stride as u64)
        .min(len as u64) as usize
}

pub(super) fn field(value: &Value, key: &str, limit: usize) -> String {
    excerpt(value[key].as_str().unwrap_or_default(), limit)
}

fn sha(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("Missing GitHub SHA")
}

async fn contents(
    client: &ReadClient,
    root: &str,
    scope: &GithubReadScope,
    page: u64,
) -> Result<Value> {
    let path = scope.path.as_deref().unwrap_or_default();
    let mut url = client.api.join(&format!("{root}/contents"))?;
    if !path.is_empty() {
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid GitHub API root"))?
            .extend(path.split('/'));
    }
    if let Some(git_ref) = &scope.git_ref {
        url.query_pairs_mut().append_pair("ref", git_ref);
    }
    let value = decode(&client.get(&url, JSON, None).await?.0)?;
    if let Some(rows) = value.as_array() {
        let start = window_start(page, PAGE_SIZE, rows.len());
        let mut entries = Vec::new();
        for row in rows.iter().skip(start).take(PAGE_SIZE) {
            // Return the exact basename so it remains usable as a path segment.
            let name = row["name"].as_str().context("Missing GitHub entry name")?;
            ensure!(
                name.len() <= 255 && !name.contains('/') && !name.is_empty(),
                "Invalid GitHub entry name"
            );
            entries.push(json!({"name":name, "type":field(row,"type",16), "size":row["size"].as_u64(), "sha":sha(&row["sha"])?}));
        }
        let next = (start + PAGE_SIZE < rows.len()).then(|| page + 1);
        return Ok(
            json!({"kind":"directory", "path":path, "ref":scope.git_ref, "page":page, "next_page":next,
            "entries":entries, "provider_limit_reached":rows.len() >= DIRECTORY_LIMIT}),
        );
    }
    ensure!(
        value["path"] == path,
        "GitHub object does not match the requested path"
    );
    let kind = value["type"]
        .as_str()
        .context("Missing GitHub content type")?;
    let text = (kind == "file" && value["encoding"] == "base64")
        .then(|| value["content"].as_str())
        .flatten()
        .and_then(|raw| {
            STANDARD
                .decode(
                    raw.bytes()
                        .filter(|b| !b.is_ascii_whitespace())
                        .collect::<Vec<_>>(),
                )
                .ok()
        })
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .filter(|text| !text.contains('\0'));
    let text = text.as_deref().map(visible_text);
    let (window, next) = if let Some(text) = &text {
        let start = text.floor_char_boundary(window_start(page, FILE_PAGE_BYTES, text.len()));
        let end = text.floor_char_boundary(window_start(page + 1, FILE_PAGE_BYTES, text.len()));
        (
            Some(&text[start..end]),
            (end < text.len()).then(|| page + 1),
        )
    } else {
        (None, None)
    };
    Ok(
        json!({"kind":kind, "path":path, "ref":scope.git_ref, "size":value["size"].as_u64(),
        "sha":sha(&value["sha"])? ,"page":page,"next_page":next,"text":window}),
    )
}

async fn fetch(api: url::Url, token: Option<String>, scope: GithubReadScope) -> Result<String> {
    let repo = scope.repository;
    let root = format!("repositories/{repo}");
    let client = ReadClient::new(api, token);
    use GithubReadOperation::*;
    let page = scope.page.unwrap_or(1);
    let state = Some(scope.state.unwrap_or(GithubReadState::All));
    let op = scope.operation;
    let value = if matches!(op, Issue | Issues | IssueComments | Repository) {
        let repository = client.json(&root).await?;
        ensure!(
            positive(&repository["id"])? == repo,
            "GitHub repository does not match the read scope"
        );
        if op == Repository {
            json!({"id":repo,"name":super::bounded_text(&repository["full_name"]),"description":super::bounded_text(&repository["description"]),"default_branch":super::bounded_text(&repository["default_branch"]),"private":repository["private"],"archived":repository["archived"],"has_issues":repository["has_issues"]})
        } else {
            issues(&client, &root, &repository, &scope, page, state).await?
        }
    } else {
        match op {
            Contents => contents(&client, &root, &scope, page).await?,
            Branches => {
                let (value, next) = client.page(&format!("{root}/branches"), page, None).await?;
                let mut branches = Vec::new();
                for row in page_rows(&value)? {
                    let name = row["name"].as_str().context("Missing GitHub branch name")?;
                    branches.push(json!({"name":name,"sha":sha(&row["commit"]["sha"])? ,"protected":row["protected"].as_bool()}));
                }
                json!({"page":page,"next_page":next,"branches":branches})
            }
            Pulls => {
                let (value, next) = client.page(&format!("{root}/pulls"), page, state).await?;
                let mut pulls = Vec::new();
                for row in page_rows(&value)? {
                    ensure!(
                        positive(&row["base"]["repo"]["id"])? == repo,
                        "GitHub PR does not match the repository"
                    );
                    pulls.push(json!({"number":positive(&row["number"])? ,"title":field(row,"title",LIST_TEXT),"state":field(row,"state",16),"draft":row["draft"].as_bool()}));
                }
                json!({"page":page,"next_page":next,"pulls":pulls})
            }
            _ => pull(&client, &root, &scope, page).await?,
        }
    };
    let text = match (op, value) {
        (Diff, Value::String(diff)) => diff,
        (_, value) => value.to_string(),
    };
    ensure!(
        (1..=MAX_OUTPUT).contains(&text.len()),
        "GitHub read result is outside its limit"
    );
    Ok(text)
}

async fn issues(
    client: &ReadClient,
    root: &str,
    repository: &Value,
    scope: &GithubReadScope,
    page: u64,
    state: Option<GithubReadState>,
) -> Result<Value> {
    // Cross-check the API's repository_url against the verified numeric
    // repository. Never follow a URL supplied in an API payload.
    let name = repository["full_name"]
        .as_str()
        .context("Missing GitHub repository name")?;
    let (owner, repo_name) = name
        .split_once('/')
        .context("Invalid GitHub repository name")?;
    ensure!(
        [owner, repo_name]
            .into_iter()
            .all(|part| !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))),
        "Invalid GitHub repository name"
    );
    let expected = client.api.join(&format!("repos/{name}"))?;
    let evidence = |row: &Value, number| {
        row.get("pull_request").is_none()
            && positive(&row["number"]).ok() == Some(number)
            && row["repository_url"]
                .as_str()
                .and_then(|s| url::Url::parse(s).ok())
                .as_ref()
                == Some(&expected)
    };
    if let Some(number) = scope.number {
        let row = client.json(&format!("{root}/issues/{number}")).await?;
        ensure!(
            evidence(&row, number),
            "GitHub issue does not match the read scope"
        );
        if scope.operation == GithubReadOperation::IssueComments {
            let target = client.api.join(&format!("repos/{name}/issues/{number}"))?;
            comments(client, root, number, target.as_str(), page).await
        } else {
            Ok(
                json!({"number":number,"title":super::bounded_text(&row["title"]),"state":field(&row,"state",16),"body":super::bounded_text(&row["body"])}),
            )
        }
    } else {
        let (value, next) = client.page(&format!("{root}/issues"), page, state).await?;
        let rows = page_rows(&value)?;
        let mut summaries = Vec::new();
        for row in rows.iter().filter(|row| row.get("pull_request").is_none()) {
            let number = positive(&row["number"])?;
            ensure!(
                evidence(row, number),
                "GitHub issue does not match the read scope"
            );
            summaries.push(json!({"number":number,"title":field(row,"title",LIST_TEXT),"state":field(row,"state",16)}));
        }
        Ok(json!({"page":page,"next_page":next,"issues":summaries}))
    }
}

async fn comments(
    client: &ReadClient,
    root: &str,
    number: u64,
    issue_url: &str,
    page: u64,
) -> Result<Value> {
    let (value, next) = client
        .page(&format!("{root}/issues/{number}/comments"), page, None)
        .await?;
    let mut comments = Vec::new();
    for row in page_rows(&value)? {
        ensure!(
            row["issue_url"] == issue_url,
            "GitHub comment does not match the issue or PR"
        );
        comments.push(json!({"id":positive(&row["id"])? ,"author":field(&row["user"],"login",64),"body":field(row,"body",LIST_TEXT),"created_at":field(row,"created_at",24)}));
    }
    Ok(json!({"page":page,"next_page":next,"comments":comments}))
}

async fn pull(
    client: &ReadClient,
    root: &str,
    scope: &GithubReadScope,
    page: u64,
) -> Result<Value> {
    use GithubReadOperation::*;
    let pull = scope.number.context("Missing GitHub PR number")?;
    let path = format!("{root}/pulls/{pull}");
    let pr = client.json(&path).await?;
    ensure!(
        positive(&pr["base"]["repo"]["id"])? == scope.repository
            && positive(&pr["number"])? == pull,
        "GitHub PR does not match the read scope"
    );
    let value = match scope.operation {
        Pull => {
            let mut details = super::pull(&pr)?.body;
            details["base_ref"] = json!(field(&pr["base"], "ref", MAX_REF));
            details["head_ref"] = json!(field(&pr["head"], "ref", MAX_REF));
            details["merged"] = json!(pr["merged"].as_bool());
            details
        }
        Diff => Value::String(String::from_utf8(
            client
                .get(
                    &client.api.join(&path)?,
                    "application/vnd.github.diff",
                    None,
                )
                .await?
                .0,
        )?),
        PullComments => {
            let url = pr["issue_url"]
                .as_str()
                .context("Missing GitHub PR issue URL")?;
            comments(client, root, pull, url, page).await?
        }
        Files => {
            let (value, next) = client.page(&format!("{path}/files"), page, None).await?;
            let summary: Vec<_> = page_rows(&value)?
                .iter()
                .map(|row| {
                    json!({
                "path":field(row,"filename",LIST_TEXT),"path_truncated":row["filename"].as_str().is_some_and(|path| path.len() > LIST_TEXT),"status":field(row,"status",16),
                "additions":row["additions"].as_u64(),"deletions":row["deletions"].as_u64(),
                "patch":row["patch"].as_str().map(|s| excerpt(s,LIST_SMALL_TEXT))})
                })
                .collect();
            json!({"page":page,"next_page":next,"files":summary})
        }
        Reviews => {
            let (value, next) = client.page(&format!("{path}/reviews"), page, None).await?;
            let summary: Vec<_> = page_rows(&value)?.iter().map(|row| json!({"id":row["id"].as_u64(),"author":field(&row["user"],"login",64),"state":field(row,"state",24),"body":field(row,"body",LIST_TEXT),"commit_id":field(row,"commit_id",40)})).collect();
            json!({"page":page,"next_page":next,"reviews":summary})
        }
        Checks => {
            let head = sha(&pr["head"]["sha"])?;
            let (value, next) = client
                .page(&format!("{root}/commits/{head}/check-runs"), page, None)
                .await?;
            let rows = page_rows(&value["check_runs"])?;
            ensure!(
                rows.iter().all(|r| r["head_sha"] == head),
                "GitHub checks page does not match the PR head"
            );
            let summary: Vec<_> = rows.iter().map(|row| json!({"id":row["id"].as_u64(),"name":field(row,"name",LIST_TEXT),"status":field(row,"status",24),"conclusion":row["conclusion"].as_str().map(|s| excerpt(s,24))})).collect();
            json!({"page":page,"next_page":next,"head":head,"checks":summary})
        }
        _ => anyhow::bail!("Expected a GitHub PR operation"),
    };
    Ok(value)
}

//! DL.AgentGithubWrite. Model calls can only stage immutable local drafts.
use super::{Github, Route, decode, live, positive};
use crate::{
    Actor, ExecutionController, Request, agent_tool::McpCorrelation, kernel::Turn,
    mcp::WorkerReceipt, store::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Read, sync::mpsc, time::Duration};
use ureq::http::HeaderValue;
use url::Url;

mod push;

pub(crate) const ALIAS: &str = "dl_github_write_draft";
const MAX_CALLS: u64 = 4;
const MAX_PENDING: u64 = 16;
const MAX_TEXT: usize = 4096;
const MAX_TITLE: usize = 256;
const MAX_BRANCH: usize = 240;

// Local only: execution handoff does not transfer mutation authority.
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS github_write_drafts(
 id INTEGER PRIMARY KEY, core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL,
 correlation TEXT NOT NULL, scope TEXT NOT NULL, route_epoch TEXT NOT NULL,
 status TEXT NOT NULL, result TEXT,
 UNIQUE(core,request,worker,correlation));
CREATE INDEX IF NOT EXISTS github_write_recent ON github_write_drafts(core,id);
CREATE INDEX IF NOT EXISTS github_write_pending ON github_write_drafts(core,status,route_epoch);
UPDATE github_write_drafts SET status='unknown' WHERE status='issued';";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubIssueState {
    Open,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubMergeMethod {
    Merge,
    Squash,
    Rebase,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum GithubWriteOperation {
    IssueComment {
        number: u64,
        body: String,
    },
    PullComment {
        number: u64,
        body: String,
    },
    CreateIssue {
        title: String,
        body: String,
    },
    UpdateIssue {
        number: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        state: Option<GithubIssueState>,
    },
    CreatePull {
        head: String,
        base: String,
        title: String,
        body: String,
        draft: bool,
    },
    MergePull {
        number: u64,
        head_sha: String,
        method: GithubMergeMethod,
    },
    PushBranch {
        branch: String,
        commit: String,
    },
}

pub(crate) fn schema(offer: &Offer) -> Value {
    let mut operations = vec![
        "issue_comment",
        "pull_comment",
        "create_issue",
        "update_issue",
        "create_pull",
        "merge_pull",
    ];
    if offer.workspace.is_some() {
        operations.push("push_branch");
    }
    let mut schema = json!({"type":"object","additionalProperties":false,"required":["operation"],"properties":{
        "operation":{"type":"string","enum":operations},
        "number":{"type":"integer","minimum":1,"maximum":i64::MAX},
        "title":{"type":"string","maxLength":MAX_TITLE},"body":{"type":"string","maxLength":MAX_TEXT},
        "state":{"type":"string","enum":["open","closed"]},
        "head":{"type":"string","maxLength":MAX_BRANCH},"base":{"type":"string","maxLength":MAX_BRANCH},"draft":{"type":"boolean"},
        "head_sha":{"type":"string","minLength":40,"maxLength":40},"method":{"type":"string","enum":["merge","squash","rebase"]},
        "branch":{"type":"string","maxLength":MAX_BRANCH},"commit":{"type":"string","minLength":40,"maxLength":40}
    }});
    if offer.repository == 0 {
        schema["required"] = json!(["operation", "repository"]);
        schema["properties"]["repository"] =
            json!({"type":"string","description":"GitHub owner/repo"});
    }
    schema
}

pub(crate) fn parse(args: Value) -> Result<GithubWriteOperation> {
    let action: GithubWriteOperation = serde_json::from_value(args)?;
    ensure!(action.valid(), "Invalid GitHub draft arguments");
    Ok(action)
}

fn safe_text(s: &str, limit: usize) -> bool {
    s.len() <= limit
        && s.chars().all(|c| {
            matches!(c, '\n' | '\r' | '\t')
                || (c >= ' '
                    && c != '\u{7f}'
                    && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        })
}

fn title_text(s: &str) -> bool {
    safe_text(s, MAX_TITLE) && !s.trim_ascii().is_empty() && s.chars().all(|c| c >= ' ')
}

fn branch(s: &str) -> bool {
    (1..=MAX_BRANCH).contains(&s.len())
        && s != "@"
        && !s.contains("..")
        && !s.ends_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_/ .".contains(&b) && b != b' ')
        && s.split('/')
            .all(|p| !p.is_empty() && !p.starts_with('.') && !p.ends_with(".lock"))
}

fn sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl GithubWriteOperation {
    fn valid(&self) -> bool {
        use GithubWriteOperation::*;
        let id = |n| (1..=i64::MAX as u64).contains(&n);
        match self {
            IssueComment { number, body } | PullComment { number, body } => {
                id(*number) && safe_text(body, MAX_TEXT) && !body.trim_ascii().is_empty()
            }
            CreateIssue { title, body } => title_text(title) && safe_text(body, MAX_TEXT),
            UpdateIssue {
                number,
                title,
                body,
                state,
            } => {
                id(*number)
                    && (title.is_some() || body.is_some() || state.is_some())
                    && title.as_deref().is_none_or(title_text)
                    && body.as_deref().is_none_or(|s| safe_text(s, MAX_TEXT))
            }
            CreatePull {
                head,
                base,
                title,
                body,
                ..
            } => {
                branch(head)
                    && branch(base)
                    && head != base
                    && title_text(title)
                    && safe_text(body, MAX_TEXT)
            }
            MergePull {
                number, head_sha, ..
            } => id(*number) && sha(head_sha),
            PushBranch {
                branch: name,
                commit,
            } => branch(name) && sha(commit),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub offered: Offer,
    pub operation: GithubWriteOperation,
    pub slug: Option<String>,
    pub correlation: McpCorrelation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub repository: u64,
    epoch: String,
    pub workspace: Option<std::path::PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Scope {
    connection: u64,
    instance: u64,
    repository: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slug: Option<String>,
    operation: GithubWriteOperation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    workspace: Option<std::path::PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GithubWriteStatus {
    Pending,
    Stale,
    Rejected,
    Issued,
    NotSent,
    Confirmed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubWriteDraft {
    pub id: u64,
    pub repository: u64,
    pub slug: Option<String>,
    pub operation: GithubWriteOperation,
    pub workspace: Option<std::path::PathBuf>,
    pub status: GithubWriteStatus,
    /// The Issue/PR or comment ID in a confirmed GitHub response, when applicable.
    pub result: Option<GithubWriteReceipt>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubWriteReceipt {
    pub number: Option<u64>,
    pub comment_id: Option<u64>,
    pub merge_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pushed_commit: Option<String>,
}

struct Row {
    id: u64,
    request: String,
    encoded: String,
    epoch: String,
    status: String,
    result: Option<String>,
}

impl Row {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            request: row.get(1)?,
            encoded: row.get(2)?,
            epoch: row.get(3)?,
            status: row.get(4)?,
            result: row.get(5)?,
        })
    }

    fn route<'a>(
        &self,
        github: &'a Github,
        s: &Store,
        core: Actor,
        scope: &Scope,
    ) -> Result<Option<(Url, &'a HeaderValue)>> {
        let r: Request = serde_json::from_str(&self.request)?;
        if !on_device(s, core)
            || r.core != core
            || s.kernel.superseded(&r)
            || !crate::runner::terminal_lineage(&s.kernel, &r)
        {
            return Ok(None);
        }
        if matches!(scope.operation, GithubWriteOperation::PushBranch { .. })
            && !s
                .github_push_source(core)
                .is_some_and(|(workspace, _)| scope.workspace.as_ref() == Some(&workspace))
        {
            return Ok(None);
        }
        if scope.slug.is_some() {
            let Some(account) = github
                .account
                .as_ref()
                .filter(|account| account.epoch == self.epoch)
            else {
                return Ok(None);
            };
            return Ok(Some((Url::parse(super::PUBLIC_API)?, &account.token)));
        }
        Ok(github
            .routes
            .get(&(core, scope.connection))
            .filter(|route| {
                route.write_epoch == self.epoch
                    && route.binding.instance == scope.instance
                    && route.binding.repository == scope.repository
                    && route.token.is_some()
            })
            .and_then(|route| Some((route.binding.api.clone(), route.token.as_ref()?))))
    }
}

#[derive(Default)]
pub(super) struct Runner {
    current: BTreeMap<u64, mpsc::Receiver<Completion>>,
}

enum Completion {
    NotSent,
    Confirmed(GithubWriteReceipt),
    Unknown,
}

fn on_device(s: &Store, core: Actor) -> bool {
    live(s, core) && matches!(s.execution_controller(), ExecutionController::Local(_))
}

fn used(db: &Connection, r: &Request, actor: Actor) -> Result<u64> {
    Ok(db.query_row(
        "SELECT count(*) FROM github_write_drafts WHERE core=?1 AND request=?2 AND worker=?3",
        params![r.core, serde_json::to_string(r)?, actor],
        |row| row.get(0),
    )?)
}

fn pending(db: &Connection, core: Actor, route: &Route) -> Result<u64> {
    pending_epoch(db, core, &route.write_epoch)
}

fn pending_epoch(db: &Connection, core: Actor, epoch: &str) -> Result<u64> {
    Ok(db.query_row("SELECT count(*) FROM github_write_drafts WHERE core=?1 AND status='pending' AND route_epoch=?2",
        params![core, epoch], |row| row.get(0))?)
}

impl Github {
    // The desktop has one target. No implicit target selection with several bindings.
    fn write_route(&self, core: Actor) -> Option<&Route> {
        let mut routes = self.routes.iter().filter(|((c, _), _)| *c == core);
        let (_, route) = routes.next()?;
        (routes.next().is_none() && route.token.is_some()).then_some(route)
    }

    pub(crate) fn write_offer(&self, s: &Store, r: &Request, t: Turn) -> Result<Option<Offer>> {
        if !on_device(s, r.core)
            || !s.kernel.owns(r, t)
            || !crate::team::live(&s.kernel, r, t.actor)
            || s.idle_task_source(r)?.is_some()
        {
            return Ok(None);
        }
        if let Some(account) = &self.account {
            return Ok((used(s.mcp_db(), r, t.actor)? < MAX_CALLS
                && pending_epoch(s.mcp_db(), r.core, &account.epoch)? < MAX_PENDING)
                .then(|| Offer {
                    repository: 0,
                    epoch: account.epoch.clone(),
                    workspace: s
                        .github_push_source(r.core)
                        .map(|(path, _)| path)
                        .filter(|path| path.join(".git").exists()),
                }));
        }
        let Some(route) = self.write_route(r.core) else {
            return Ok(None);
        };
        Ok((used(s.mcp_db(), r, t.actor)? < MAX_CALLS
            && pending(s.mcp_db(), r.core, route)? < MAX_PENDING)
            .then(|| Offer {
                repository: route.binding.repository,
                epoch: route.write_epoch.clone(),
                workspace: if route.binding.api.as_str() == "https://api.github.com/" {
                    s.github_push_source(r.core)
                        .map(|(workspace, _)| workspace)
                        .filter(|path| path.join(".git").exists())
                } else {
                    None
                },
            }))
    }

    pub(crate) fn stage_write(
        &self,
        s: &Store,
        r: &Request,
        t: Turn,
        generation: u64,
        selection: &Selection,
    ) -> Result<bool> {
        if generation != s.generation
            || !selection.operation.valid()
            || self.write_offer(s, r, t)?.as_ref() != Some(&selection.offered)
        {
            return Ok(false);
        }
        let (connection, instance, repository) = if selection.offered.repository == 0 {
            if !selection.slug.as_deref().is_some_and(super::valid_slug) {
                return Ok(false);
            }
            (0, 0, 0)
        } else {
            let Some(route) = self.write_route(r.core) else {
                return Ok(false);
            };
            (
                route.binding.connection,
                route.binding.instance,
                route.binding.repository,
            )
        };
        let workspace = if matches!(selection.operation, GithubWriteOperation::PushBranch { .. }) {
            let Some(path) = &selection.offered.workspace else {
                return Ok(false);
            };
            Some(path.clone())
        } else {
            None
        };
        let scope = Scope {
            connection,
            instance,
            repository,
            slug: selection.slug.clone(),
            operation: selection.operation.clone(),
            workspace,
        };
        let tx = s.mcp_db().unchecked_transaction()?;
        let inserted = tx.execute("INSERT INTO github_write_drafts(core,request,worker,correlation,scope,route_epoch,status)
            VALUES (?1,?2,?3,?4,?5,?6,'pending') ON CONFLICT DO NOTHING",
            params![r.core,serde_json::to_string(r)?,t.actor,serde_json::to_string(&selection.correlation)?,serde_json::to_string(&scope)?,selection.offered.epoch])?;
        tx.commit()?;
        Ok(inserted == 1)
    }

    pub(crate) fn write_drafts(&self, s: &Store, core: Actor) -> Result<Vec<GithubWriteDraft>> {
        if !s.foreground || !s.active_session(core) {
            return Ok(Vec::new());
        }
        let db = s.mcp_db();
        let mut q = db.prepare_cached(
            "SELECT id,request,scope,route_epoch,status,result FROM github_write_drafts
            WHERE core=?1 ORDER BY (status='pending' AND route_epoch=?2) DESC, id DESC LIMIT 32",
        )?;
        let mut out = Vec::new();
        let epoch = self
            .account
            .as_ref()
            .map(|account| account.epoch.as_str())
            .or_else(|| {
                self.write_route(core)
                    .map(|route| route.write_epoch.as_str())
            })
            .unwrap_or_default();
        for row in q.query_map(params![core, epoch], Row::read)? {
            let row = row?;
            let scope: Scope = serde_json::from_str(&row.encoded)?;
            let status = match row.status.as_str() {
                "pending" if row.route(self, s, core, &scope)?.is_some() => {
                    GithubWriteStatus::Pending
                }
                "pending" => GithubWriteStatus::Stale,
                "rejected" => GithubWriteStatus::Rejected,
                "issued" => GithubWriteStatus::Issued,
                "confirmed" => GithubWriteStatus::Confirmed,
                "not_sent" => GithubWriteStatus::NotSent,
                _ => GithubWriteStatus::Unknown,
            };
            out.push(GithubWriteDraft {
                id: row.id,
                repository: scope.repository,
                slug: scope.slug,
                operation: scope.operation,
                workspace: scope.workspace,
                status,
                result: row
                    .result
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?,
            });
        }
        out.sort_by_key(|draft| draft.id);
        Ok(out)
    }

    pub(crate) fn review_write(
        &mut self,
        s: &Store,
        core: Actor,
        reviewed: &GithubWriteDraft,
        approve: bool,
    ) -> Result<bool> {
        if !on_device(s, core) {
            return Ok(false);
        }
        let tx = s.mcp_db().unchecked_transaction()?;
        let row = tx
            .query_row(
                "SELECT id,request,scope,route_epoch,status,result FROM github_write_drafts
            WHERE id=?1 AND core=?2",
                params![reviewed.id, core],
                Row::read,
            )
            .optional()?;
        let Some(row) = row else { return Ok(false) };
        let scope: Scope = serde_json::from_str(&row.encoded)?;
        if row.status != "pending"
            || reviewed.repository != scope.repository
            || reviewed.slug != scope.slug
            || reviewed.operation != scope.operation
            || reviewed.workspace != scope.workspace
        {
            return Ok(false);
        }
        let prepared = if approve {
            let Some((api, token)) = row.route(self, s, core, &scope)? else {
                return Ok(false);
            };
            let scratch = if scope.workspace.is_some() {
                let Some((_, private)) = s.github_push_source(core) else {
                    return Ok(false);
                };
                Some(private)
            } else {
                None
            };
            Some((api, token.clone(), scratch))
        } else {
            None
        };
        let next = if approve { "issued" } else { "rejected" };
        ensure!(
            tx.execute(
                "UPDATE github_write_drafts SET status=?1 WHERE id=?2 AND status='pending'",
                params![next, row.id]
            )? == 1,
            "GitHub draft is no longer pending"
        );
        tx.commit()?;

        if let Some((api, token, scratch)) = prepared {
            let (send, recv) = mpsc::channel();
            match std::thread::Builder::new()
                .name("dl-github-write".into())
                .spawn(move || {
                    let _ = send.send(execute(api, token, scope, scratch.as_deref()));
                }) {
                Ok(_) => {
                    self.writes.current.insert(row.id, recv);
                }
                Err(_) => settle(s.mcp_db(), row.id, Completion::NotSent)?,
            }
        }
        Ok(true)
    }
}

impl Runner {
    pub(super) fn busy(&self) -> bool {
        !self.current.is_empty()
    }

    pub(super) fn pump(&mut self, s: &Store) -> Result<bool> {
        let mut changed = false;
        let mut done = Vec::new();
        for (&id, rx) in &self.current {
            match rx.try_recv() {
                Ok(result) => done.push((id, result)),
                Err(mpsc::TryRecvError::Disconnected) => done.push((id, Completion::Unknown)),
                Err(mpsc::TryRecvError::Empty) => (),
            }
        }
        for (id, result) in done {
            // Already crossed the issue boundary. If the authority left this
            // host, do not mutate its state or dispatch a replacement attempt.
            if s.foreground && matches!(s.execution_controller(), ExecutionController::Local(_)) {
                settle(s.mcp_db(), id, result)?;
                changed = true;
            }
            self.current.remove(&id);
        }
        Ok(changed)
    }
}

fn settle(db: &Connection, id: u64, result: Completion) -> Result<()> {
    let (status, data) = match result {
        Completion::NotSent => ("not_sent", None),
        Completion::Confirmed(receipt) => ("confirmed", Some(serde_json::to_string(&receipt)?)),
        Completion::Unknown => ("unknown", None),
    };
    db.execute(
        "UPDATE github_write_drafts SET status=?1,result=?2 WHERE id=?3 AND status='issued'",
        params![status, data, id],
    )?;
    Ok(())
}

pub(crate) fn receipts(db: &Connection, r: &Request, actor: Actor) -> Result<Vec<WorkerReceipt>> {
    let mut q = db.prepare_cached("SELECT id,scope,correlation FROM github_write_drafts WHERE core=?1 AND request=?2 AND worker=?3 ORDER BY id LIMIT ?4")?;
    let mut rows = q.query(params![r.core, serde_json::to_string(r)?, actor, MAX_CALLS])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let scope: Scope = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let mut arguments = serde_json::to_value(scope.operation)?;
        let repository = if let Some(slug) = scope.slug {
            arguments["repository"] = json!(slug);
            json!(slug)
        } else {
            json!(scope.repository)
        };
        out.push(WorkerReceipt {alias:ALIAS.into(),correlation:serde_json::from_str(&row.get::<_,String>(2)?)?,
            arguments,
            result:json!({"draft":row.get::<_,u64>(0)?,"repository":repository,"state":"draft_staged","message":"Only a draft was staged. Do not report this as published; the session owner must review it."}),error:false});
    }
    Ok(out)
}

struct Client {
    api: Url,
    agent: ureq::Agent,
    auth: HeaderValue,
}

fn body(mut reply: ureq::http::Response<ureq::Body>, status: u16) -> Result<Value> {
    ensure!(reply.status() == status, "Unexpected GitHub response");
    let mut bytes = Vec::new();
    reply
        .body_mut()
        .with_config()
        .limit(super::MAX_PAYLOAD as u64)
        .reader()
        .read_to_end(&mut bytes)?;
    decode(&bytes)
}

impl Client {
    fn get(&self, path: &str) -> Result<Value> {
        body(
            self.agent
                .get(self.api.join(path)?.as_str())
                .header("accept", "application/vnd.github+json")
                .header("user-agent", "Daat-Locus-GitHub-Write")
                .header("authorization", &self.auth)
                .call()?,
            200,
        )
    }
}

struct Exchange {
    verb: ureq::http::Method,
    url: Url,
    body: Value,
    status: u16,
    evidence: Url,
    object_id: Option<u64>,
}

fn repo_anchor(client: &Client, repo: u64, root: &str) -> Result<Url> {
    let row = client.get(root)?;
    ensure!(
        positive(&row["id"])? == repo,
        "GitHub repository does not match the draft"
    );
    let name = row["full_name"]
        .as_str()
        .context("Missing GitHub repository name")?;
    let (owner, name) = name
        .split_once('/')
        .context("Invalid GitHub repository name")?;
    ensure!(
        [owner, name]
            .into_iter()
            .all(|s| !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))),
        "Invalid GitHub repository name"
    );
    Ok(client.api.join(&format!("repos/{owner}/{name}"))?)
}

fn issue_identity(row: &Value, repo: &Url, n: u64, is_pull: bool) -> bool {
    row["repository_url"] == repo.as_str()
        && row["number"].as_u64() == Some(n)
        && row["pull_request"].is_object() == is_pull
}

fn prepare(client: &Client, scope: &Scope) -> Result<Exchange> {
    use GithubWriteOperation::*;
    use ureq::http::Method;
    let root = format!("repositories/{}", scope.repository);
    let repository = repo_anchor(client, scope.repository, &root)?;
    let mut evidence = repository.clone();
    let mut object_id = None;
    let (verb, path, data, status) = match &scope.operation {
        IssueComment { number, body } | PullComment { number, body } => {
            let row = client.get(&format!("{root}/issues/{number}"))?;
            ensure!(
                issue_identity(
                    &row,
                    &repository,
                    *number,
                    matches!(scope.operation, PullComment { .. })
                ),
                "GitHub issue or PR does not match the draft"
            );
            evidence
                .path_segments_mut()
                .map_err(|_| anyhow::anyhow!("Invalid repository URL"))?
                .extend(["issues", &number.to_string()]);
            (
                Method::POST,
                format!("{root}/issues/{number}/comments"),
                json!({"body":body}),
                201,
            )
        }
        CreateIssue { title, body } => (
            Method::POST,
            format!("{root}/issues"),
            json!({"title":title,"body":body}),
            201,
        ),
        UpdateIssue {
            number,
            title,
            body,
            state,
        } => {
            let path = format!("{root}/issues/{number}");
            let row = client.get(&path)?;
            ensure!(
                issue_identity(&row, &repository, *number, false),
                "GitHub issue does not match the draft"
            );
            object_id = Some(positive(&row["id"])?);
            let mut data = json!({});
            if let Some(title) = title {
                data["title"] = json!(title);
            }
            if let Some(body) = body {
                data["body"] = json!(body);
            }
            if let Some(state) = state {
                data["state"] = json!(state);
            }
            (Method::PATCH, path, data, 200)
        }
        CreatePull {
            head,
            base,
            title,
            body,
            draft,
        } => (
            Method::POST,
            format!("{root}/pulls"),
            json!({"head":head,"base":base,"title":title,"body":body,"draft":draft}),
            201,
        ),
        MergePull {
            number,
            head_sha,
            method,
        } => {
            let pr = client.get(&format!("{root}/pulls/{number}"))?;
            ensure!(
                pr["base"]["repo"]["id"].as_u64() == Some(scope.repository)
                    && pr["number"].as_u64() == Some(*number)
                    && pr["head"]["sha"]
                        .as_str()
                        .is_some_and(|s| s.eq_ignore_ascii_case(head_sha)),
                "GitHub PR head does not match the draft"
            );
            (
                Method::PUT,
                format!("{root}/pulls/{number}/merge"),
                json!({"sha":head_sha,"merge_method":method}),
                200,
            )
        }
        PushBranch { .. } => anyhow::bail!("Git push is not a REST operation"),
    };
    Ok(Exchange {
        verb,
        url: client.api.join(&path)?,
        body: data,
        status,
        evidence,
        object_id,
    })
}

fn receipt(scope: &Scope, exchange: &Exchange, row: &Value) -> Result<GithubWriteReceipt> {
    use GithubWriteOperation::*;
    let mut out = GithubWriteReceipt {
        number: None,
        comment_id: None,
        merge_sha: None,
        pushed_commit: None,
    };
    let body_eq = |want: &String| {
        row["body"].as_str() == Some(want) || (want.is_empty() && row["body"].is_null())
    };
    match &scope.operation {
        IssueComment { number, body } | PullComment { number, body } => {
            ensure!(
                row["issue_url"] == exchange.evidence.as_str() && body_eq(body),
                "GitHub comment receipt mismatch"
            );
            out.number = Some(*number);
            out.comment_id = Some(positive(&row["id"])?);
        }
        CreateIssue { title, body } => {
            let n = positive(&row["number"])?;
            ensure!(
                issue_identity(row, &exchange.evidence, n, false)
                    && row["title"] == *title
                    && body_eq(body),
                "GitHub issue receipt mismatch"
            );
            out.number = Some(n);
        }
        UpdateIssue {
            number,
            title,
            body,
            state,
        } => {
            ensure!(
                issue_identity(row, &exchange.evidence, *number, false)
                    && Some(positive(&row["id"])?) == exchange.object_id
                    && title.as_ref().is_none_or(|v| row["title"] == *v)
                    && body.as_ref().is_none_or(body_eq)
                    && state.is_none_or(|v| row["state"] == json!(v)),
                "GitHub issue update receipt mismatch"
            );
            out.number = Some(*number);
        }
        CreatePull {
            head,
            base,
            title,
            body,
            draft,
        } => {
            ensure!(
                row["base"]["repo"]["id"].as_u64() == Some(scope.repository)
                    && row["head"]["repo"]["id"].as_u64() == Some(scope.repository)
                    && row["base"]["ref"] == *base
                    && row["head"]["ref"] == *head
                    && row["title"] == *title
                    && body_eq(body)
                    && row["draft"].as_bool() == Some(*draft),
                "GitHub PR receipt mismatch"
            );
            out.number = Some(positive(&row["number"])?);
        }
        MergePull { number, .. } => {
            let merge_sha = row["sha"]
                .as_str()
                .filter(|s| sha(s))
                .context("Missing GitHub merge SHA")?;
            ensure!(
                row["merged"].as_bool() == Some(true),
                "GitHub did not confirm the merge"
            );
            out.number = Some(*number);
            out.merge_sha = Some(merge_sha.to_owned());
        }
        PushBranch { .. } => anyhow::bail!("Git push requires a receive-pack receipt"),
    }
    Ok(out)
}

fn execute(
    api: Url,
    auth: HeaderValue,
    mut scope: Scope,
    scratch: Option<&std::path::Path>,
) -> Completion {
    if let Some(slug) = &scope.slug {
        let Ok(repository) = super::resolve_slug(&auth, slug) else {
            return Completion::NotSent;
        };
        scope.repository = repository;
    }
    let client = Client {
        api,
        auth,
        agent: ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(20)))
            .build()
            .into(),
    };
    if let GithubWriteOperation::PushBranch { branch, commit } = &scope.operation {
        let (Some(workspace), Some(scratch)) = (scope.workspace.as_deref(), scratch) else {
            return Completion::NotSent;
        };
        return push::execute(
            &client,
            scope.repository,
            workspace,
            scratch,
            branch,
            commit,
        );
    }
    let Ok(exchange) = prepare(&client, &scope) else {
        return Completion::NotSent;
    };
    let request = match exchange.verb {
        ureq::http::Method::POST => client.agent.post(exchange.url.as_str()),
        ureq::http::Method::PATCH => client.agent.patch(exchange.url.as_str()),
        ureq::http::Method::PUT => client.agent.put(exchange.url.as_str()),
        _ => return Completion::NotSent,
    };
    let response = request
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "Daat-Locus-GitHub-Write")
        .header("authorization", &client.auth)
        .send_json(&exchange.body);
    match response
        .map_err(anyhow::Error::from)
        .and_then(|r| body(r, exchange.status))
        .and_then(|r| receipt(&scope, &exchange, &r))
    {
        Ok(receipt) => Completion::Confirmed(receipt),
        Err(_) => Completion::Unknown,
    }
}

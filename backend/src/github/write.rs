//! DL.AgentGithubWrite: direct Bash commands over the configured GitHub connection.
use super::{Github, Route, decode, live, positive};
use crate::{Actor, Request, kernel::Turn, store::Store};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{io::Read, sync::mpsc, time::Duration};
use ureq::http::HeaderValue;
use url::Url;

mod checkout;

pub(crate) const ALIAS: &str = "github_write";
pub(crate) const CLONE: &str = "github_clone";
const MAX_TEXT: usize = 4096;
const MAX_TITLE: usize = 256;
const MAX_BRANCH: usize = 240;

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
    Api {
        request: super::api::GithubApiRequest,
    },
    Clone {
        destination: String,
        #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
        git_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pull: Option<u64>,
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
    if offer.repository == 0 {
        operations.push("api");
    }
    let mut schema = json!({"type":"object","additionalProperties":true,"required":["operation"],"properties":{
        "operation":{"type":"string","enum":operations},
        "number":{"type":"integer","minimum":1,"maximum":i64::MAX},
        "title":{"type":"string","maxLength":MAX_TITLE},"body":{"type":"string","maxLength":MAX_TEXT},
        "state":{"type":"string","enum":["open","closed"]},
        "head":{"type":"string","maxLength":MAX_BRANCH},"base":{"type":"string","maxLength":MAX_BRANCH},"draft":{"type":"boolean"},
        "head_sha":{"type":"string","minLength":40,"maxLength":40},"method":{"type":"string","enum":["merge","squash","rebase"]}
    }});
    if offer.repository == 0 {
        schema["properties"]["repository"] = json!({"type":"string","description":"GitHub owner/repo, required except for operation=api"});
        schema["properties"]["request"] = super::api::schema();
    }
    schema
}

pub(crate) fn clone_schema() -> Value {
    json!({"type":"object","additionalProperties":true,"required":["repository","destination"],"properties":{
        "repository":{"type":"string","description":"GitHub owner/repo"},
        "destination":{"type":"string","description":"New directory name directly under the workspace"},
        "ref":{"type":"string","description":"Optional branch, tag or exact commit SHA"},
        "pull":{"type":"integer","minimum":1,"maximum":i64::MAX,"description":"Optional PR number"}
    }})
}

pub(crate) fn parse(mut args: Value) -> Result<GithubWriteOperation> {
    let fields: &[&str] = if args["operation"] == "clone" {
        &["operation", "repository", "destination", "ref", "pull"]
    } else {
        &[
            "operation",
            "repository",
            "number",
            "title",
            "body",
            "state",
            "head",
            "base",
            "draft",
            "head_sha",
            "method",
            "request",
        ]
    };
    crate::agent_tool::retain_fields(&mut args, fields)?;
    if args["operation"] == "api"
        && let Some(request) = args.get_mut("request")
    {
        super::api::project_arguments(request)?;
    }
    let action: GithubWriteOperation = serde_json::from_value(args)?;
    ensure!(action.valid(), "Invalid GitHub write arguments");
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
            Api { request } => request.admits(false).is_ok(),
            Clone {
                destination,
                git_ref,
                pull,
            } => {
                checkout::valid_destination(destination)
                    && git_ref
                        .as_deref()
                        .is_none_or(|name| branch(name) && !name.starts_with('-'))
                    && pull.is_none_or(id)
                    && !(git_ref.is_some() && pull.is_some())
            }
        }
    }

    fn uses_workspace(&self) -> bool {
        matches!(self, Self::Clone { .. })
    }

    fn account_only(&self) -> bool {
        matches!(self, Self::Api { .. } | Self::Clone { .. })
    }

    pub(crate) fn needs_repository(&self) -> bool {
        !matches!(self, Self::Api { .. })
    }
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub offered: Offer,
    pub operation: GithubWriteOperation,
    pub slug: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub repository: u64,
    epoch: String,
    pub clone_root: Option<std::path::PathBuf>,
}

struct Scope {
    repository: u64,
    slug: Option<String>,
    operation: GithubWriteOperation,
    workspace: Option<std::path::PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubWriteReceipt {
    pub number: Option<u64>,
    pub comment_id: Option<u64>,
    pub merge_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<String>,
}

enum Completion {
    NotSent(String),
    Rejected(Value),
    Confirmed(GithubWriteReceipt),
    Unknown(Option<Value>),
}

pub(crate) fn unknown(response: Option<Value>) -> (Value, bool) {
    (
        json!({"state":"unknown","error":"GitHub outcome is unconfirmed","response":response}),
        true,
    )
}

impl Github {
    // The desktop has one target. No implicit target selection with several bindings.
    fn write_route(&self, core: Actor) -> Option<&Route> {
        let mut routes = self.routes.iter().filter(|((c, _), _)| *c == core);
        let (_, route) = routes.next()?;
        (routes.next().is_none() && route.token.is_some()).then_some(route)
    }

    pub(crate) fn write_offer(&self, s: &Store, r: &Request, t: Turn) -> Result<Option<Offer>> {
        if !live(s, r.core)
            || !s.kernel.owns(r, t)
            || !crate::team::live(&s.kernel, r, t.actor)
            || !crate::runner::terminal_lineage(&s.kernel, r)
        {
            return Ok(None);
        }
        if let Some(account) = &self.account {
            return Ok(Some(Offer {
                repository: 0,
                epoch: account.epoch.clone(),
                clone_root: s.github_workspace(r.core),
            }));
        }
        let Some(route) = self.write_route(r.core) else {
            return Ok(None);
        };
        Ok(Some(Offer {
            repository: route.binding.repository,
            epoch: route.write_epoch.clone(),
            clone_root: None,
        }))
    }

    pub(crate) fn begin_write(
        &self,
        s: &Store,
        r: &Request,
        turn: Turn,
        generation: u64,
        selection: Selection,
    ) -> Result<mpsc::Receiver<(Value, bool)>> {
        ensure!(
            generation == s.generation
                && !s.kernel.superseded(r)
                && self.write_offer(s, r, turn)?.as_ref() == Some(&selection.offered),
            "GitHub connection or workspace changed"
        );
        let Selection {
            offered,
            operation,
            slug,
        } = selection;
        ensure!(operation.valid(), "Invalid GitHub write arguments");
        let workspace = if operation.uses_workspace() {
            Some(
                offered
                    .clone_root
                    .context("Session workspace is unavailable")?,
            )
        } else {
            None
        };
        let (api, auth) = if offered.repository == 0 {
            let account = self
                .account
                .as_ref()
                .context("GitHub sign-in is unavailable")?;
            ensure!(
                !operation.needs_repository() || slug.as_deref().is_some_and(super::valid_slug),
                "Expected GitHub owner/repo"
            );
            (Url::parse(super::PUBLIC_API)?, account.token.clone())
        } else {
            ensure!(
                !operation.account_only() && slug.is_none(),
                "Operation is not available for this GitHub connection"
            );
            let route = self
                .write_route(r.core)
                .context("GitHub repository connection is unavailable")?;
            (
                route.binding.api.clone(),
                route
                    .token
                    .clone()
                    .context("GitHub connection has no token")?,
            )
        };
        let scope = Scope {
            repository: offered.repository,
            slug,
            operation,
            workspace,
        };
        let (send, recv) = mpsc::channel();
        std::thread::Builder::new()
            .name("dl-github-write".into())
            .spawn(move || {
                let result = match execute(api, auth, scope) {
                    Completion::NotSent(error) => (json!({"executed":false,"error":error}), true),
                    Completion::Rejected(response) => {
                        (json!({"state":"rejected","response":response}), true)
                    }
                    Completion::Confirmed(receipt) => {
                        (json!({"state":"confirmed","receipt":receipt}), false)
                    }
                    Completion::Unknown(response) => unknown(response),
                };
                let _ = send.send(result);
            })?;
        Ok(recv)
    }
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
        "GitHub repository identity mismatch"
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
                "GitHub issue or PR identity mismatch"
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
                "GitHub issue identity mismatch"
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
                "GitHub PR head SHA mismatch"
            );
            (
                Method::PUT,
                format!("{root}/pulls/{number}/merge"),
                json!({"sha":head_sha,"merge_method":method}),
                200,
            )
        }
        Api { .. } | Clone { .. } => {
            anyhow::bail!("Not a typed GitHub REST operation")
        }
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
        api_result: None,
        checkout: None,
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
        Api { .. } | Clone { .. } => {
            anyhow::bail!("Not a typed GitHub REST receipt")
        }
    }
    Ok(out)
}

fn execute(api: Url, auth: HeaderValue, mut scope: Scope) -> Completion {
    if let GithubWriteOperation::Api { request } = &scope.operation {
        return match request.execute(&auth, false) {
            Ok(Some(result))
                if result["status"]
                    .as_u64()
                    .is_some_and(|status| (400..500).contains(&status)) =>
            {
                Completion::Rejected(result)
            }
            Ok(Some(result))
                if result["status"]
                    .as_u64()
                    .is_none_or(|status| !(200..300).contains(&status))
                    || result["graphql_unconfirmed"] == true =>
            {
                Completion::Unknown(Some(result))
            }
            Ok(Some(result)) => Completion::Confirmed(GithubWriteReceipt {
                number: None,
                comment_id: None,
                merge_sha: None,
                api_result: Some(result),
                checkout: None,
            }),
            Ok(None) => Completion::Unknown(None),
            Err(error) => Completion::NotSent(error.to_string()),
        };
    }
    if let Some(slug) = &scope.slug {
        scope.repository = match super::resolve_slug(&auth, slug) {
            Ok(repository) => repository,
            Err(error) => return Completion::NotSent(error.to_string()),
        };
    }
    if let GithubWriteOperation::Clone {
        destination,
        git_ref,
        pull,
    } = &scope.operation
    {
        let (Some(slug), Some(workspace)) = (scope.slug.as_deref(), scope.workspace.as_deref())
        else {
            return Completion::NotSent("Missing repository or workspace for checkout".into());
        };
        return checkout::execute(
            &auth,
            slug,
            workspace,
            destination,
            git_ref.as_deref(),
            *pull,
        );
    }
    let client = Client {
        api,
        auth,
        agent: ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(20)))
            .build()
            .into(),
    };
    let exchange = match prepare(&client, &scope) {
        Ok(exchange) => exchange,
        Err(error) => return Completion::NotSent(error.to_string()),
    };
    let request = match exchange.verb {
        ureq::http::Method::POST => client.agent.post(exchange.url.as_str()),
        ureq::http::Method::PATCH => client.agent.patch(exchange.url.as_str()),
        ureq::http::Method::PUT => client.agent.put(exchange.url.as_str()),
        _ => return Completion::NotSent("Unsupported GitHub write method".into()),
    };
    let response = request
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "Daat-Locus-GitHub-Write")
        .header("authorization", &client.auth)
        .send_json(&exchange.body);
    let Ok(response) = response else {
        return Completion::Unknown(None);
    };
    let status = response.status().as_u16();
    if status != exchange.status {
        let response = json!({"status":status,"body":body(response, status).ok()});
        return if (400..500).contains(&status) {
            Completion::Rejected(response)
        } else {
            Completion::Unknown(Some(response))
        };
    }
    match body(response, exchange.status).and_then(|r| receipt(&scope, &exchange, &r)) {
        Ok(receipt) => Completion::Confirmed(receipt),
        Err(error) => Completion::Unknown(Some(json!({"status":status,"error":error.to_string()}))),
    }
}

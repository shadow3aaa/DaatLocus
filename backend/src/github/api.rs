//! Account-scoped REST and GraphQL, with the read/write split determined locally.
use crate::{
    http_port::{self, HttpErrorKind, HttpMethod, HttpRequest, RedirectPolicy},
    time_port::Duration,
};
use anyhow::{Context, Result, ensure};
use async_graphql_parser::{parse_query, types::OperationType};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use url::Url;

pub(crate) const READ: &str = "github_api_read";
const FIELDS: &[&str] = &[
    "protocol",
    "method",
    "endpoint",
    "parameters",
    "body",
    "query",
    "variables",
];
const MAX_INPUT: usize = 16_384;
const MAX_RESULT: usize = 12_288;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum GithubApiMethod {
    #[default]
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
}

impl From<GithubApiMethod> for HttpMethod {
    fn from(method: GithubApiMethod) -> Self {
        match method {
            GithubApiMethod::Get => Self::Get,
            GithubApiMethod::Head => Self::Head,
            GithubApiMethod::Post => Self::Post,
            GithubApiMethod::Put => Self::Put,
            GithubApiMethod::Patch => Self::Patch,
            GithubApiMethod::Delete => Self::Delete,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case", deny_unknown_fields)]
pub enum GithubApiRequest {
    Rest {
        method: GithubApiMethod,
        endpoint: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        parameters: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<Value>,
    },
    Graphql {
        query: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        variables: BTreeMap<String, Value>,
    },
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","required":["protocol"],"additionalProperties":true,"properties":{
        "protocol":{"type":"string","enum":["rest","graphql"]},
        "method":{"type":"string","enum":["GET","HEAD","POST","PUT","PATCH","DELETE"]},
        "endpoint":{"type":"string","description":"Relative GitHub API path, such as repos/owner/name/releases. Put query parameters in parameters."},
        "parameters":{"type":"object","additionalProperties":{"type":"string"}},
        "body":{"description":"JSON request body for a REST write"},
        "query":{"type":"string","description":"One GraphQL operation; fragments are permitted"},
        "variables":{"type":"object"}
    }})
}

pub(crate) fn project_arguments(args: &mut Value) -> Result<()> {
    // `parameters`, `body`, and `variables` are declared open payloads.
    crate::agent_tool::retain_fields(args, FIELDS)
}

pub(super) fn segment(part: &str) -> bool {
    !part.is_empty()
        && !matches!(part, "." | "..")
        && part
            .bytes()
            .all(|b| b.is_ascii_graphic() && !b"/\\%?#".contains(&b))
}

impl GithubApiRequest {
    fn prepare(&self) -> Result<(HttpMethod, Url, Option<Value>, bool)> {
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_INPUT,
            "GitHub API arguments exceed the byte limit"
        );
        let mut url = Url::parse(super::PUBLIC_API)?;
        match self {
            Self::Rest {
                method,
                endpoint,
                parameters,
                body,
            } => {
                let path = endpoint.strip_prefix('/').unwrap_or(endpoint);
                ensure!(
                    path.len() <= 2048
                        && !path.eq_ignore_ascii_case("graphql")
                        && path.split('/').all(segment),
                    "Expected a relative REST endpoint; use the GraphQL protocol for graphql"
                );
                let read = matches!(method, GithubApiMethod::Get | GithubApiMethod::Head);
                ensure!(
                    !read || body.is_none(),
                    "REST reads cannot include a request body"
                );
                url.path_segments_mut()
                    .map_err(|_| anyhow::anyhow!("Invalid GitHub API origin"))?
                    .pop_if_empty()
                    .extend(path.split('/'));
                if !parameters.is_empty() {
                    url.query_pairs_mut().extend_pairs(parameters);
                }
                Ok(((*method).into(), url, body.clone(), read))
            }
            Self::Graphql { query, variables } => {
                let doc = parse_query(query)
                    .map_err(|_| anyhow::anyhow!("Invalid GitHub GraphQL document"))?;
                let mut operations = doc.operations.iter();
                ensure!(
                    operations.len() == 1,
                    "Expected exactly one GitHub GraphQL operation"
                );
                let kind = operations
                    .next()
                    .context("No GitHub GraphQL operation")?
                    .1
                    .node
                    .ty;
                ensure!(
                    kind != OperationType::Subscription,
                    "GitHub GraphQL subscriptions are unavailable"
                );
                url.set_path("/graphql");
                Ok((
                    HttpMethod::Post,
                    url,
                    Some(json!({"query":query,"variables":variables})),
                    kind == OperationType::Query,
                ))
            }
        }
    }

    pub(crate) fn admits(&self, for_read: bool) -> Result<()> {
        ensure!(
            self.prepare()?.3 == for_read,
            "GitHub API reads and writes must use separate tools"
        );
        Ok(())
    }

    pub(crate) async fn execute(&self, auth: &str, for_read: bool) -> Result<Option<Value>> {
        let (method, url, body, read) = self.prepare()?;
        ensure!(
            read == for_read,
            "GitHub API request does not match the command's method class"
        );
        let mut request = HttpRequest::new(method, url.as_str())
            .https_only(true)
            .redirects(RedirectPolicy::None)
            .global_timeout(Duration::from_secs(30))
            .header("accept", "application/vnd.github+json")
            .header("user-agent", "Daat-Locus-GitHub-API")
            .header("authorization", auth);
        if let Some(body) = body {
            request = request.json_body(&body)?;
        }
        let (head, mut stream) = match http_port::send_streaming(request).await {
            Ok(response) => response,
            Err(_) => return Ok(None),
        };
        let status = head.status;
        // Only expose authorization scope names, never request credentials or
        // provider headers generally. A 403 may also mean rate limits or policy.
        let scopes = |name| {
            head.header(name)
                .filter(|s| s.len() <= 1024)
                .map(str::to_owned)
        };
        let authorization = if status == 401 {
            Some(json!({"code":"github_login_required","message":super::login::MESSAGE}))
        } else if matches!(status, 403 | 404) {
            Some(
                json!({"granted_scopes":scopes("x-oauth-scopes"),"accepted_scopes":scopes("x-accepted-oauth-scopes")}),
            )
        } else {
            None
        };
        let link = head
            .header("link")
            .filter(|s| s.len() <= 2048)
            .map(str::to_owned);
        let mut data = Vec::new();
        let mut read_ok = true;
        loop {
            match stream.next_chunk().await {
                Ok(Some(chunk)) => {
                    let remaining = (MAX_RESULT + 1).saturating_sub(data.len());
                    if chunk.len() >= remaining {
                        data.extend_from_slice(&chunk[..remaining]);
                        if data.len() > MAX_RESULT {
                            stream.abort();
                            break;
                        }
                    } else {
                        data.extend_from_slice(&chunk);
                    }
                }
                Ok(None) => break,
                Err(err) if err.kind == HttpErrorKind::BodyTooLarge => {
                    read_ok = false;
                    break;
                }
                Err(_) => {
                    read_ok = false;
                    break;
                }
            }
        }
        let complete = read_ok && data.len() <= MAX_RESULT;
        let parsed = if complete {
            serde_json::from_slice::<Value>(&data).ok()
        } else {
            None
        };
        data.truncate(MAX_RESULT);
        let text = if parsed.is_none() && !data.is_empty() {
            std::str::from_utf8(&data).ok()
        } else {
            None
        };
        let graph_ok = !matches!(self, Self::Graphql { .. })
            || parsed.as_ref().is_some_and(|v| {
                v.get("data").is_some_and(|d| !d.is_null())
                    && v.get("errors")
                        .is_none_or(|e| e.as_array().is_some_and(Vec::is_empty))
            });
        // Keep the factual outcome even when the body itself cannot fit in the result.
        let graphql_unconfirmed = !read && !graph_ok && (200..300).contains(&status);
        let mut result = json!({"status":status,"body":parsed,"text":text,"truncated":!complete,"pagination":link,"authorization":authorization});
        if serde_json::to_vec(&result)?.len() > 16_384 {
            result = json!({"status":status,"truncated":true,"pagination":link,"authorization":authorization});
        }
        if graphql_unconfirmed {
            result["graphql_unconfirmed"] = json!(true);
        }
        Ok(Some(result))
    }
}

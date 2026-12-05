//! Bounded, account-scoped GitHub.com search (DL.AgentGithubRead.Search).
use super::{PUBLIC_API, decode, read, valid_slug};
use crate::agent_tool::McpCorrelation;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ureq::http::HeaderValue;
use url::Url;

pub(crate) const ALIAS: &str = "dl_github_search";
const MAX_QUERY_BYTES: usize = 256;
const MAX_PAGE: u64 = 100;
const RESULT_LIMIT: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Repositories,
    Code,
    Issues,
    PullRequests,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    kind: Kind,
    query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repository: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<u64>,
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub query: Query,
    pub epoch: String,
    pub correlation: McpCorrelation,
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","required":["kind","query"],"additionalProperties":false,"properties":{
        "kind":{"type":"string","enum":["repositories","code","issues","pull_requests"]},
        "query":{"type":"string","minLength":1,"maxLength":MAX_QUERY_BYTES,
            "description":"GitHub search terms and qualifiers, at most 256 UTF-8 bytes, without control characters."},
        "repository":{"type":"string","maxLength":201,"description":"Optional exact github.com owner/repo; not allowed for repository search."},
        "page":{"type":"integer","minimum":1,"maximum":MAX_PAGE}
    }})
}

pub(crate) fn parse(args: Value) -> Result<Query> {
    let query: Query = serde_json::from_value(args)?;
    ensure!(query.valid(), "Invalid GitHub search arguments");
    Ok(query)
}

impl Query {
    pub(super) fn valid(&self) -> bool {
        (1..=MAX_QUERY_BYTES).contains(&self.query.len())
            && self.query.chars().all(|c| !c.is_control())
            && self
                .repository
                .as_deref()
                .is_none_or(|slug| self.kind != Kind::Repositories && valid_slug(slug))
            && (1..=MAX_PAGE).contains(&self.page.unwrap_or(1))
    }

    fn qualified(&self) -> String {
        let mut text = self.query.clone();
        match self.kind {
            Kind::Issues => text.push_str(" is:issue"),
            Kind::PullRequests => text.push_str(" is:pr"),
            _ => {}
        }
        if let Some(repository) = &self.repository {
            text.push_str(" repo:");
            text.push_str(repository);
        }
        text
    }

    fn matches_hit(&self, repository: Option<&str>, is_pull: bool) -> bool {
        self.repository.as_deref().is_none_or(|expected| {
            repository.is_some_and(|actual| actual.eq_ignore_ascii_case(expected))
        }) && match self.kind {
            Kind::Issues => !is_pull,
            Kind::PullRequests => is_pull,
            _ => true,
        }
    }
}

impl Kind {
    fn route(self) -> &'static str {
        match self {
            Self::Repositories => "search/repositories",
            Self::Code => "search/code",
            Self::Issues | Self::PullRequests => "search/issues",
        }
    }

    fn repository(self, row: &Value) -> Option<&str> {
        match self {
            Self::Repositories => row["full_name"].as_str(),
            Self::Code => row["repository"]["full_name"].as_str(),
            Self::Issues | Self::PullRequests => row["repository_url"]
                .as_str()?
                .strip_prefix(PUBLIC_API)?
                .strip_prefix("repos/"),
        }
        .filter(|slug| valid_slug(slug))
    }

    fn summary(self, row: &Value, repository: Option<&str>) -> Value {
        let mut summary = match self {
            Self::Repositories => json!({"repository":repository,
                "description":read::field(row,"description",read::LIST_TEXT),
                "default_branch":read::field(row,"default_branch",read::LIST_SMALL_TEXT),
                "private":row["private"].as_bool()}),
            Self::Code => {
                let path = read::field(row, "path", read::LIST_TEXT);
                let path_truncated = row["path"].as_str().is_some_and(|raw| raw != path.as_str());
                json!({"repository":repository,"path":path,"path_truncated":path_truncated})
            }
            Self::Issues | Self::PullRequests => json!({"repository":repository,
                "number":row["number"].as_u64().filter(|&n| read::bounded_id(n)),
                "title":read::field(row,"title",read::LIST_TEXT),
                "state":read::field(row,"state",16)}),
        };
        let link = row["html_url"].as_str().filter(|s| {
            s.len() <= 1024
                && s.starts_with("https://github.com/")
                && !s.chars().any(|c| c.is_control() || c == '\\')
        });
        summary["url"] = json!(link);
        summary
    }
}

pub(super) fn fetch(token: HeaderValue, query: Query) -> Result<String> {
    let api = Url::parse(PUBLIC_API)?;
    let client = read::ReadClient::new(api.clone(), Some(token));
    let page = query.page.unwrap_or(1);
    let mut url = api.join(query.kind.route())?;
    url.query_pairs_mut()
        .append_pair("q", &query.qualified())
        .append_pair("page", &page.to_string())
        .append_pair("per_page", &RESULT_LIMIT.to_string());
    let (bytes, next) = client.get(&url, read::JSON, Some(page))?;
    let value = decode(&bytes)?;
    let rows = value["items"]
        .as_array()
        .context("Invalid GitHub search page")?;
    // Qualifiers are not evidence of a match. Only return hits whose reported
    // repository and issue/PR identity match the requested filters.
    let items: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            let repository = query.kind.repository(row);
            query
                .matches_hit(repository, row.get("pull_request").is_some())
                .then(|| query.kind.summary(row, repository))
        })
        .take(RESULT_LIMIT)
        .collect();
    let text = json!({"kind":query.kind,"page":page,"next_page":next.filter(|&n| n <= MAX_PAGE),
        "incomplete_results":value["incomplete_results"].as_bool(),
        "items":items})
    .to_string();
    ensure!(
        text.len() <= read::MAX_OUTPUT,
        "GitHub search result exceeded its byte limit"
    );
    Ok(text)
}

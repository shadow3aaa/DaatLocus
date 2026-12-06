//! Built-in, read-only GitHub ingress. Credentials and in-flight requests stay in memory.
use crate::{
    Actor, ThreadTopic,
    agent_routing::{Channel, GithubKind, Source, Trigger},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Read,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};
use ureq::http::HeaderValue;

pub(crate) mod api;
pub(crate) mod automation;
pub(crate) mod login;
pub(crate) mod read;
pub(crate) mod search;
pub(crate) mod write;
const MAX_PAYLOAD: usize = 2 * 1024 * 1024;
const API_WINDOW: usize = 20;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS github_instances(
 id INTEGER PRIMARY KEY, api TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS github_ingress_bindings(
 core INTEGER NOT NULL, connection INTEGER NOT NULL, instance INTEGER NOT NULL, repository INTEGER NOT NULL,
 PRIMARY KEY(core,connection), UNIQUE(core,instance,repository)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS github_poll_cursors(
 core INTEGER NOT NULL, connection INTEGER NOT NULL, next_page INTEGER NOT NULL CHECK(next_page >= 2),
 PRIMARY KEY(core,connection)) WITHOUT ROWID;";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubIngressOptions {
    pub instance: u64,
    pub repository: u64,
    /// `https://api.github.com` or an explicitly configured GitHub Enterprise API root.
    pub api_base: String,
    /// Optional for public API reads. Stored only in memory.
    pub token: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GithubIngressReport {
    pub received: usize,
    pub inserted: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum GithubPollStatus {
    Idle,
    Running,
    Applied(GithubIngressReport),
    Failed(String),
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Binding {
    core: Actor,
    connection: u64,
    instance: u64,
    repository: u64,
    api: url::Url,
}

pub(crate) struct Ingress {
    trigger: Trigger,
    topic: ThreadTopic,
}

impl Ingress {
    pub(crate) fn into_parts(self) -> (Trigger, ThreadTopic) {
        (self.trigger, self.topic)
    }
}

struct Candidate {
    associated_repository: u64,
    number: u64,
    object: u64,
    revision: String,
    body: Value,
}

impl Binding {
    fn normalize(&self, repository: u64, row: Candidate) -> Result<Ingress> {
        ensure!(
            repository == self.repository && row.associated_repository == self.repository,
            "GitHub event has a different repository identity"
        );
        ensure!(
            row.number > 0 && row.object > 0 && !row.revision.is_empty(),
            "GitHub event is missing its stable identity"
        );
        Ok(Ingress {
            trigger: Trigger {
                core: self.core,
                origin: Source::Github {
                    connection: self.connection,
                    instance: self.instance,
                    repository,
                    pull: row.number,
                    kind: GithubKind::Pull,
                    object: row.object,
                    revision: row.revision,
                },
                source_id: "github-object".into(),
                thread: None,
                channel: Channel::Conversation,
                content: serde_json::to_string(&row.body)?,
                links: Vec::new(),
                changes_goal: false,
            },
            topic: ThreadTopic {
                domain: "github/pull".into(),
                key: format!("{}/{}/{}", self.instance, repository, row.number),
            },
        })
    }
}

struct PollPage {
    events: Vec<Ingress>,
    next: Option<u64>,
}

type Receiver = mpsc::Receiver<Result<PollPage>>;

pub(super) struct Route {
    binding: Binding,
    token: Option<HeaderValue>,
    job: Option<(u64, Option<u64>, Receiver)>,
    status: GithubPollStatus,
    identity: Arc<()>,
    write_epoch: String,
}

#[derive(Default)]
pub(crate) struct Github {
    pub(super) routes: BTreeMap<(Actor, u64), Route>,
    account: Option<Account>,
    automations: automation::Runner,
}

struct Account {
    token: HeaderValue,
    epoch: String,
}

const PUBLIC_API: &str = "https://api.github.com/";

pub(crate) fn valid_slug(slug: &str) -> bool {
    slug.split_once('/').is_some_and(|(owner, repo)| {
        [owner, repo].into_iter().all(|s| {
            (1..=100).contains(&s.len())
                && !matches!(s, "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        })
    })
}

fn epoch() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Could not create GitHub binding identity"))?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

fn auth_header(token: &str) -> Result<HeaderValue> {
    ensure!(
        !token.is_empty() && token.len() <= 4096 && token.bytes().all(|b| b.is_ascii_graphic()),
        "Invalid GitHub token"
    );
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))?;
    auth.set_sensitive(true);
    Ok(auth)
}

fn resolve_slug(auth: &HeaderValue, slug: &str) -> Result<u64> {
    ensure!(valid_slug(slug), "Invalid GitHub repository name");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let response = agent
        .get(&format!("{PUBLIC_API}repos/{slug}"))
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "Daat-Locus-GitHub")
        .header("authorization", auth)
        .call()?;
    ensure!(response.status() == 200, "GitHub repository is unavailable");
    let mut bytes = Vec::new();
    response
        .into_body()
        .with_config()
        .limit(MAX_PAYLOAD as u64)
        .reader()
        .read_to_end(&mut bytes)?;
    let row = decode(&bytes)?;
    ensure!(
        row["full_name"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(slug)),
        "GitHub returned another repository"
    );
    positive(&row["id"])
}

impl Github {
    pub(crate) fn set_account(&mut self, token: Option<&str>) -> Result<()> {
        let token = token.map(auth_header).transpose()?;
        if self.account.as_ref().map(|a| &a.token) != token.as_ref() {
            self.account = token
                .map(|token| -> Result<Account> {
                    Ok(Account {
                        token,
                        epoch: epoch()?,
                    })
                })
                .transpose()?;
        }
        Ok(())
    }

    pub(crate) fn has_bound_repository(&self, core: Actor) -> bool {
        self.account.is_some() || self.routes.keys().any(|(session, _)| *session == core)
    }
    pub(crate) fn configure(
        &mut self,
        s: &mut Store,
        core: Actor,
        connection: u64,
        options: GithubIngressOptions,
    ) -> Result<()> {
        ensure!(
            s.foreground && s.active_session(core),
            "GitHub Session is unavailable"
        );
        let valid_id = |id| (1..=i64::MAX as u64).contains(&id);
        ensure!(
            [connection, options.instance, options.repository]
                .into_iter()
                .all(valid_id),
            "Invalid GitHub binding identity"
        );
        let key = (core, connection);
        ensure!(
            self.routes.len() < 16 || self.routes.contains_key(&key),
            "Too many active GitHub bindings"
        );
        let binding = Binding {
            core,
            connection,
            instance: options.instance,
            repository: options.repository,
            api: checked_api(&options.api_base)?,
        };
        let token = options.token.as_deref().map(auth_header).transpose()?;
        let write_epoch = epoch()?;
        install_binding(s.github_db(), &binding)?;
        self.routes.insert(
            key,
            Route {
                binding,
                token,
                job: None,
                status: GithubPollStatus::Idle,
                identity: Arc::new(()),
                write_epoch,
            },
        );
        Ok(())
    }

    pub(crate) fn disconnect(&mut self, core: Actor, connection: u64) {
        self.routes.remove(&(core, connection));
    }

    pub(crate) fn start_poll(&mut self, s: &mut Store, core: Actor, connection: u64) -> Result<()> {
        ensure!(live(s, core), "GitHub Session is unavailable");
        let route = self
            .routes
            .get_mut(&(core, connection))
            .context("GitHub binding is unavailable")?;
        ensure!(route.job.is_none(), "GitHub API poll already running");
        let binding = route.binding.clone();
        let previous = poll_cursor(s.github_db(), core, connection)?;
        let token = route.token.clone();
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("dl-github-poll".into())
            .spawn(move || {
                let _ = tx.send(fetch(binding, token, previous));
            })?;
        route.status = GithubPollStatus::Running;
        route.job = Some((s.generation, previous, rx));
        Ok(())
    }

    pub(crate) fn status(&self, core: Actor, connection: u64) -> Option<GithubPollStatus> {
        self.routes
            .get(&(core, connection))
            .map(|route| route.status.clone())
    }

    pub(crate) fn needs_pump(&self) -> bool {
        self.routes
            .values()
            .any(|route| matches!(route.status, GithubPollStatus::Running))
    }

    pub(crate) fn automations_due(&self, s: &Store) -> bool {
        self.automations.due(s, self.account.is_some())
    }

    pub(crate) fn pump_polls(&mut self, s: &mut Store) -> Result<bool> {
        let mut changed = false;
        for (&(core, connection), route) in &mut self.routes {
            // Reconfiguring or disconnecting replaces the Route and drops its receiver.
            if let Some((generation, previous, rx)) = &route.job {
                let previous = *previous;
                let result = if *generation != s.generation || !live(s, core) {
                    Err(anyhow::anyhow!(
                        "GitHub API poll lost its Session or execution generation"
                    ))
                } else {
                    match rx.try_recv() {
                        Ok(rows) => rows,
                        Err(mpsc::TryRecvError::Empty) => continue,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            Err(anyhow::anyhow!("GitHub API poll stopped"))
                        }
                    }
                };
                route.job = None;
                route.status = match result.and_then(|page| {
                    s.agent_router(core).ingest_github(page.events, |tx| {
                        checkpoint_poll(tx, core, connection, previous, page.next)
                    })
                }) {
                    Ok(report) => GithubPollStatus::Applied(report),
                    Err(error) => GithubPollStatus::Failed(error.to_string()),
                };
                changed = true;
            }
        }
        Ok(changed)
    }

    pub(crate) fn pump(&mut self, s: &mut Store) -> Result<bool> {
        let changed = self.pump_polls(s)?;
        let automations = self.automations.pump(s, self.account.as_ref())?;
        Ok(changed || automations)
    }
}

fn live(s: &Store, core: Actor) -> bool {
    s.foreground && s.kernel.online() && s.active_session(core)
}

fn checked_api(raw: &str) -> Result<url::Url> {
    let mut url = url::Url::parse(raw).map_err(|_| anyhow::anyhow!("Invalid GitHub API URL"))?;
    let path = url.path().trim_end_matches('/');
    ensure!(
        url.scheme() == "https"
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(path, "" | "/api/v3"),
        "Use a HTTPS GitHub API root without URL credentials, query or fragment"
    );
    let path = format!("{path}/");
    url.set_path(&path);
    Ok(url)
}

fn install_binding(db: &mut Connection, b: &Binding) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute(
        "INSERT INTO github_instances VALUES (?1,?2) ON CONFLICT(id) DO NOTHING",
        params![b.instance, b.api.as_str()],
    )?;
    let api: String = tx.query_row(
        "SELECT api FROM github_instances WHERE id=?1",
        [b.instance],
        |row| row.get(0),
    )?;
    ensure!(
        api == b.api.as_str(),
        "GitHub instance is already bound to another API root"
    );
    let ids = params![b.core as i64, b.connection];
    let stored = tx.query_row("SELECT instance,repository FROM github_ingress_bindings WHERE core=?1 AND connection=?2", ids,
        |r| Ok((r.get::<_,u64>(0)?,r.get::<_,u64>(1)?))).optional()?;
    ensure!(
        stored.is_none_or(|v| v == (b.instance, b.repository)),
        "GitHub binding is already scoped to a different repository"
    );
    if stored.is_none() {
        tx.execute(
            "INSERT INTO github_ingress_bindings VALUES (?1,?2,?3,?4)",
            params![b.core as i64, b.connection, b.instance, b.repository],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn decode(bytes: &[u8]) -> Result<Value> {
    let crate::agent_tool::StrictValue(value) =
        serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("Invalid GitHub JSON body"))?;
    Ok(value)
}

fn poll_cursor(db: &Connection, core: Actor, connection: u64) -> Result<Option<u64>> {
    Ok(db
        .query_row(
            "SELECT next_page FROM github_poll_cursors WHERE core=?1 AND connection=?2",
            params![core, connection],
            |r| r.get(0),
        )
        .optional()?)
}

fn checkpoint_poll(
    tx: &Connection,
    core: Actor,
    connection: u64,
    previous: Option<u64>,
    next: Option<u64>,
) -> Result<()> {
    ensure!(
        poll_cursor(tx, core, connection)? == previous,
        "GitHub poll cursor changed"
    );
    if let Some(n) = next {
        tx.execute(
            "INSERT INTO github_poll_cursors VALUES (?1,?2,?3)
            ON CONFLICT(core,connection) DO UPDATE SET next_page=excluded.next_page",
            params![core, connection, n],
        )?;
    } else {
        tx.execute(
            "DELETE FROM github_poll_cursors WHERE core=?1 AND connection=?2",
            params![core, connection],
        )?;
    }
    Ok(())
}

fn positive(value: &Value) -> Result<u64> {
    value
        .as_u64()
        .filter(|id| *id != 0)
        .context("Missing GitHub object identity")
}

fn stamp(value: &Value) -> Result<&str> {
    let text = value.as_str().context("Missing GitHub object timestamp")?;
    ensure!(
        text.len() == 20
            && text.ends_with('Z')
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || b"-:TZ".contains(&b)),
        "Invalid GitHub timestamp"
    );
    Ok(text)
}

fn bounded_text(value: &Value) -> &str {
    let text = value.as_str().unwrap_or_default();
    &text[..text.floor_char_boundary(2048)]
}

fn pull(row: &Value) -> Result<Candidate> {
    let updated = stamp(&row["updated_at"])?;
    let head = row["head"]["sha"]
        .as_str()
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .context("Missing GitHub PR head SHA")?;
    let state = row["state"]
        .as_str()
        .filter(|s| matches!(*s, "open" | "closed"))
        .context("Invalid GitHub PR state")?;
    let draft = row["draft"]
        .as_bool()
        .context("Missing GitHub PR draft flag")?;
    let number = positive(&row["number"])?;
    Ok(Candidate {
        associated_repository: positive(&row["base"]["repo"]["id"])?,
        number,
        object: positive(&row["id"])?,
        revision: format!(
            "{updated}/{head}/{state}/{}",
            if draft { "draft" } else { "ready" }
        ),
        body: json!({"kind":"pull","number":number,"title":bounded_text(&row["title"]), "state":state,"draft":draft,"head":head,"updated_at":updated,
            "body":bounded_text(&row["body"])}),
    })
}

fn next_page(headers: &ureq::http::HeaderMap, root: &url::Url, page: u64) -> Result<Option<u64>> {
    let mut next = None;
    for line in headers.get_all("link") {
        let line = line.to_str().context("Invalid GitHub pagination header")?;
        for entry in line.split(',') {
            let Some((target, relation)) = entry.trim().split_once('>') else {
                anyhow::bail!("Invalid GitHub pagination link");
            };
            if relation.trim() != "; rel=\"next\"" {
                continue;
            }
            let link = url::Url::parse(
                target
                    .strip_prefix('<')
                    .context("Invalid GitHub next link")?,
            )?;
            ensure!(
                next.is_none()
                    && link.origin() == root.origin()
                    && link.path() == root.path()
                    && link.username().is_empty()
                    && link.password().is_none()
                    && link.fragment().is_none(),
                "Invalid GitHub next page scope"
            );
            let mut numbers = link.query_pairs().filter(|(k, _)| k == "page");
            let (_, number) = numbers.next().context("Missing GitHub next page number")?;
            let number: u64 = number.parse()?;
            ensure!(
                numbers.next().is_none()
                    && page.checked_add(1) == Some(number)
                    && number <= i64::MAX as u64,
                "Invalid GitHub next page number"
            );
            // Only retain the number. The next request reconstructs the same
            // configured repo URL and query; never forward credentials to a Link.
            next = Some(number);
        }
    }
    Ok(next)
}

fn fetch(binding: Binding, token: Option<HeaderValue>, previous: Option<u64>) -> Result<PollPage> {
    let root = binding
        .api
        .join(&format!("repositories/{}/pulls", binding.repository))?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into();
    let page = previous.unwrap_or(1);
    let mut req = agent
        .get(root.as_str())
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "Daat-Locus-GitHub-Ingress")
        .query("state", "all")
        .query("sort", "updated")
        .query("direction", "desc")
        .query("per_page", API_WINDOW.to_string())
        .query("page", page.to_string());
    if let Some(token) = token {
        req = req.header("authorization", token);
    }
    let mut response = req.call().map_err(|e| match e {
        ureq::Error::StatusCode(code) => anyhow::anyhow!("GitHub API returned HTTP {code}"),
        _ => anyhow::anyhow!("GitHub API read failed"),
    })?;
    ensure!(
        response.status() == 200,
        "GitHub API returned no PR snapshot page"
    );
    let next = next_page(response.headers(), &root, page)?;
    let mut data = Vec::new();
    response
        .body_mut()
        .with_config()
        .limit(MAX_PAYLOAD as u64)
        .reader()
        .read_to_end(&mut data)?;
    let value = decode(&data)?;
    let rows = value
        .as_array()
        .context("GitHub API did not return PR snapshots")?;
    ensure!(
        rows.len() <= API_WINDOW && (next.is_none() || !rows.is_empty()),
        "Invalid GitHub API page size"
    );
    let events = rows
        .iter()
        .map(|row| binding.normalize(binding.repository, pull(row)?))
        .collect::<Result<_>>()?;
    Ok(PollPage { events, next })
}

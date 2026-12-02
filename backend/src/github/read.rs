//! Exact, host-granted Worker reads over the built-in GitHub adapter.
use super::{Binding, Github, Route, decode, live, positive};
use crate::{
    Actor, Request, agent_tool::McpCorrelation, kernel::Turn, mcp::WorkerReceipt, store::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Read,
    sync::{Arc, mpsc},
    time::Duration,
};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS github_worker_read_grants(
 core INTEGER NOT NULL, worker INTEGER NOT NULL, scope TEXT NOT NULL,
 PRIMARY KEY(core,worker,scope)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS github_worker_reads(
 core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL,
 seq INTEGER NOT NULL, generation INTEGER NOT NULL, turn TEXT NOT NULL,
 scope TEXT NOT NULL, correlation TEXT NOT NULL, result TEXT,
 PRIMARY KEY(core,request,worker,seq), UNIQUE(core,request,worker,correlation)) WITHOUT ROWID;";
const REVISION: u64 = 1;
const MAX_CALLS: u64 = 8;
const MAX_OUTPUT: usize = 16384;
pub(crate) const TOOL: &str = "dl_github_read";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubReadOperation {
    Pull,
    Diff,
    Reviews,
    Checks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubReadScope {
    pub connection: u64,
    pub instance: u64,
    pub repository: u64,
    pub pull: u64,
    pub operation: GithubReadOperation,
    pub revision: u64,
}

impl GithubReadScope {
    fn valid(self) -> bool {
        self.revision == REVISION
            && [self.connection, self.instance, self.repository, self.pull]
                .into_iter()
                .all(|n| (1..=i64::MAX as u64).contains(&n))
    }

    fn matches(self, b: &Binding) -> bool {
        self.valid()
            && (self.connection, self.instance, self.repository)
                == (b.connection, b.instance, b.repository)
    }
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub scope: GithubReadScope,
    pub correlation: McpCorrelation,
}

pub(crate) fn schema(scopes: &[GithubReadScope]) -> Value {
    let field = |get: fn(&GithubReadScope) -> u64| {
        let choices: std::collections::BTreeSet<_> = scopes.iter().map(get).collect();
        json!({"type":"integer","enum":choices})
    };
    json!({"type":"object","additionalProperties":false,
        "required":["connection","instance","repository","pull","operation","revision"],"properties":{
        "connection":field(|s|s.connection),"instance":field(|s|s.instance),"repository":field(|s|s.repository),"pull":field(|s|s.pull),
        "operation":{"type":"string","enum":["pull","diff","reviews","checks"]},
        "revision":{"type":"integer","enum":[REVISION]}}})
}

fn granted(db: &Connection, core: Actor, worker: Actor, scope: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM github_worker_read_grants WHERE (core,worker,scope)=(?1,?2,?3))",
        params![core,worker,scope], |r| r.get(0))?)
}

pub(crate) fn remove_worker(db: &Connection, core: Actor, worker: Actor) -> Result<()> {
    db.execute(
        "DELETE FROM github_worker_read_grants WHERE core=?1 AND worker=?2",
        params![core, worker],
    )?;
    Ok(())
}

impl Github {
    fn read_route(&self, core: Actor, scope: GithubReadScope) -> Option<&Route> {
        self.routes
            .get(&(core, scope.connection))
            .filter(|r| scope.matches(&r.binding))
    }

    pub(crate) fn set_read_grant(
        &self,
        s: &mut Store,
        core: Actor,
        worker: Actor,
        scope: GithubReadScope,
        enabled: bool,
    ) -> Result<bool> {
        ensure!(
            s.foreground && s.active_session(core) && s.kernel.workers.get(&worker) == Some(&core),
            "GitHub read Worker is unavailable"
        );
        ensure!(
            scope.valid() && (!enabled || self.read_route(core, scope).is_some()),
            "GitHub read scope is unavailable"
        );
        let sql = if enabled {
            "INSERT INTO github_worker_read_grants VALUES (?1,?2,?3) ON CONFLICT DO NOTHING"
        } else {
            "DELETE FROM github_worker_read_grants WHERE (core,worker,scope)=(?1,?2,?3)"
        };
        Ok(s.github_db()
            .execute(sql, params![core, worker, serde_json::to_string(&scope)?])?
            == 1)
    }

    pub(crate) fn read_offers(
        &self,
        s: &Store,
        r: &Request,
        worker: Actor,
    ) -> Result<Vec<GithubReadScope>> {
        if read_count(s.mcp_db(), r, worker)? >= MAX_CALLS {
            return Ok(Vec::new());
        }
        let mut q = s.mcp_db().prepare_cached("SELECT scope FROM github_worker_read_grants WHERE (core,worker)=(?1,?2) ORDER BY scope LIMIT 32")?;
        let mut offers = Vec::new();
        for row in q.query_map(params![r.core, worker], |row| row.get::<_, String>(0))? {
            let scope = serde_json::from_str(&row?)?;
            if self.read_route(r.core, scope).is_some() {
                offers.push(scope);
            }
        }
        Ok(offers)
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
        let Some(route) = self.read_route(r.core, selected.scope) else {
            return Ok(None);
        };
        let db = s.mcp_db();
        let request = serde_json::to_string(r)?;
        let scope = serde_json::to_string(&selected.scope)?;
        let correlation = serde_json::to_string(&selected.correlation)?;
        let tx = db.unchecked_transaction()?;
        let seq = read_count(&tx, r, turn.actor)?;
        if seq >= MAX_CALLS || !granted(&tx, r.core, turn.actor, &scope)? {
            return Ok(None);
        }
        let source = serde_json::to_string(&turn)?;
        if tx.execute("INSERT INTO github_worker_reads VALUES (?1,?2,?3,?4,?5,?6,?7,?8,NULL) ON CONFLICT DO NOTHING",
            params![r.core,request,turn.actor,seq,generation,source,scope,correlation])? != 1 { return Ok(None); }
        tx.commit()?;
        let (sender, receiver) = mpsc::channel();
        let api = route.binding.api.clone();
        let auth = route.token.clone();
        let selected = selected.scope;
        // A failed spawn disconnects the receiver and is recorded as failed.
        let _ = std::thread::Builder::new()
            .name("dl-github-read".into())
            .spawn(move || {
                let _ = sender.send(fetch(api, auth, selected).ok());
            });
        Ok(Some(Pending {
            seq,
            selected,
            correlation,
            route: route.identity.clone(),
            receiver,
        }))
    }

    pub(crate) fn settle_read(
        &self,
        s: &Store,
        r: &Request,
        turn: Turn,
        generation: u64,
        pending: &Pending,
        result: Option<&str>,
    ) -> Result<()> {
        if !current(s, r, turn, generation)
            || !self
                .read_route(r.core, pending.selected)
                .is_some_and(|route| Arc::ptr_eq(&route.identity, &pending.route))
            || result.is_some_and(|text| !(1..=MAX_OUTPUT).contains(&text.len()))
        {
            return Ok(());
        }
        let scope = serde_json::to_string(&pending.selected)?;
        let tx = s.mcp_db().unchecked_transaction()?;
        if !granted(&tx, r.core, turn.actor, &scope)? {
            return Ok(());
        }
        tx.execute("UPDATE github_worker_reads SET result=?1 WHERE (core,request,worker,seq,generation,turn,scope,correlation)=(?2,?3,?4,?5,?6,?7,?8,?9) AND result IS NULL",
            params![serde_json::to_string(&result)?,r.core,serde_json::to_string(r)?,turn.actor,pending.seq,generation,serde_json::to_string(&turn)?,scope,pending.correlation])?;
        tx.commit()?;
        Ok(())
    }
}

pub(crate) struct Pending {
    seq: u64,
    selected: GithubReadScope,
    correlation: String,
    route: Arc<()>,
    pub receiver: mpsc::Receiver<Option<String>>,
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
    let mut q = db.prepare_cached("SELECT scope,correlation,result FROM github_worker_reads WHERE (core,request,worker)=(?1,?2,?3) ORDER BY seq LIMIT ?4")?;
    let mut rows = q.query(params![
        r.core,
        serde_json::to_string(r)?,
        worker,
        MAX_CALLS
    ])?;
    let mut history = Vec::new();
    while let Some(row) = rows.next()? {
        let scope: String = row.get(0)?;
        if !granted(db, r.core, worker, &scope)? {
            // Do not disclose the original arguments or a substitute reply.
            return Ok(None);
        }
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
        history.push(WorkerReceipt {
            alias: TOOL.into(),
            correlation: serde_json::from_str(&row.get::<_, String>(1)?)?,
            arguments: serde_json::from_str(&scope)?,
            error: text.is_none(),
            result: json!({"text":text}),
        });
    }
    Ok(Some(history))
}

fn fetch(
    api: url::Url,
    auth: Option<ureq::http::HeaderValue>,
    scope: GithubReadScope,
) -> Result<String> {
    let repo = scope.repository;
    let pull = scope.pull;
    let root = format!("repositories/{repo}");
    let path = format!("{root}/pulls/{pull}");
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let get = |path: &str, accept: &str| -> Result<Vec<u8>> {
        let url = api.join(path)?;
        let mut req = agent
            .get(url.as_str())
            .header("accept", accept)
            .header("user-agent", "Daat-Locus-GitHub-Read");
        if let Some(auth) = &auth {
            req = req.header("authorization", auth);
        }
        let mut reply = req.call()?;
        ensure!(reply.status() == 200, "GitHub returned no read result");
        let mut bytes = Vec::new();
        reply
            .body_mut()
            .with_config()
            .limit(super::MAX_PAYLOAD as u64)
            .reader()
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    const JSON: &str = "application/vnd.github+json";
    let pr = decode(&get(&path, JSON)?)?;
    ensure!(
        positive(&pr["base"]["repo"]["id"])? == repo && positive(&pr["number"])? == pull,
        "GitHub PR does not match the read scope"
    );
    use GithubReadOperation::*;
    let text = match scope.operation {
        Pull => super::pull(&pr)?.body.to_string(),
        Diff => String::from_utf8(get(&path, "application/vnd.github.diff")?)?,
        Reviews => {
            let value = decode(&get(&format!("{path}/reviews?per_page=20&page=1"), JSON)?)?;
            let rows = value.as_array().context("Invalid GitHub reviews page")?;
            ensure!(rows.len() <= 20, "GitHub reviews page exceeded its limit");
            let summary: Vec<_> = rows.iter().map(|row| json!({"id":row["id"],"state":row["state"],"body":super::bounded_text(&row["body"]),"commit_id":row["commit_id"]})).collect();
            json!({"page":1,"reviews":summary}).to_string()
        }
        Checks => {
            let head = pr["head"]["sha"]
                .as_str()
                .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .context("Missing GitHub PR head SHA")?;
            let value = decode(&get(
                &format!("{root}/commits/{head}/check-runs?per_page=20&page=1"),
                JSON,
            )?)?;
            let rows = value["check_runs"]
                .as_array()
                .context("Invalid GitHub checks page")?;
            ensure!(
                rows.len() <= 20 && rows.iter().all(|r| r["head_sha"] == head),
                "GitHub checks page does not match the PR head"
            );
            let summary: Vec<_> = rows.iter().map(|row| json!({"id":row["id"],"name":super::bounded_text(&row["name"]),"status":row["status"],"conclusion":row["conclusion"]})).collect();
            json!({"page":1,"head":head,"checks":summary}).to_string()
        }
    };
    ensure!(
        (1..=MAX_OUTPUT).contains(&text.len()),
        "GitHub read result is outside its limit"
    );
    Ok(text)
}

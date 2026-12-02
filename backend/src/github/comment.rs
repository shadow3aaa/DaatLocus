//! DL.AgentPullComment: immutable approval and one committed POST permit.
use super::{Github, Route, decode, live, positive};
use crate::{
    Actor,
    agent_routing::{self, ActionKey, ActionStage, Channel, Decision, Notice, NoticePermit},
    store::Store,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Read,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};
use ureq::http::HeaderValue;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS github_comment_grants(
 core INTEGER NOT NULL, batch INTEGER NOT NULL, ordinal INTEGER NOT NULL, grant TEXT NOT NULL,
 PRIMARY KEY(core,batch,ordinal)) WITHOUT ROWID;";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubCommentTarget {
    pub connection: u64,
    pub instance: u64,
    pub repository: u64,
    pub pull: u64,
    pub object: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubCommentProgress {
    Preflight,
    NotIssued,
    Sending,
    Finished,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Grant {
    core: Actor,
    batch: u64,
    index: u32,
    target: GithubCommentTarget,
    kind: Notice,
    text: String,
    version: u64,
    operation: Operation,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Operation {
    PostComment,
}

impl Grant {
    fn key(&self) -> ActionKey {
        ActionKey {
            core: self.core,
            batch: self.batch,
            index: self.index,
        }
    }

    pub(crate) fn matches(&self, key: ActionKey, kind: Notice, text: &str) -> bool {
        self.key() == key
            && self.version == 1
            && self.operation == Operation::PostComment
            && self.kind == kind
            && kind != Notice::Progress
            && self.text == text
            && (1..=4096).contains(&text.len())
    }

    fn matches_route(&self, route: &Route) -> bool {
        route.binding.core == self.core
            && route.binding.connection == self.target.connection
            && route.binding.instance == self.target.instance
            && route.binding.repository == self.target.repository
    }
}

pub(crate) fn grant(db: &Connection, key: ActionKey) -> Result<Option<Grant>> {
    let Some(batch) = i64::try_from(key.batch).ok() else {
        return Ok(None);
    };
    db.query_row(
        "SELECT grant FROM github_comment_grants WHERE core=?1 AND batch=?2 AND ordinal=?3",
        params![key.core as i64, batch, key.index],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|text| Ok(serde_json::from_str(&text)?))
    .transpose()
}

fn exact_head(db: &Connection, g: &Grant) -> Result<bool> {
    Ok(agent_routing::head_action(db, g.core)?.is_some_and(|row| {
        row.stage == ActionStage::Pending && row.issued_at.is_none() &&
        matches!(row.decision, Decision::Tell { kind, channel:Channel::PullComment, text } if g.matches(row.key, kind, &text))
    }))
}

impl Github {
    pub(crate) fn approve_comment(
        &self,
        s: &mut Store,
        core: Actor,
        key: ActionKey,
        target: GithubCommentTarget,
        text: &str,
    ) -> Result<bool> {
        ensure!(
            key.core == core && live(s, core),
            "GitHub comment Session is unavailable"
        );
        ensure!(
            target.pull > 0 && target.object > 0,
            "Missing GitHub PR identity"
        );
        let route = self
            .routes
            .get(&(core, target.connection))
            .context("GitHub connection is unavailable")?;
        let tx = s.github_db().transaction()?;
        let Some(row) = agent_routing::head_action(&tx, core)? else {
            return Ok(false);
        };
        let Decision::Tell { kind, .. } = row.decision else {
            return Ok(false);
        };
        let g = Grant {
            core,
            batch: key.batch,
            index: key.index,
            target,
            kind,
            text: text.into(),
            version: 1,
            operation: Operation::PostComment,
        };
        if !g.matches_route(route) || !exact_head(&tx, &g)? || grant(&tx, key)?.is_some() {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO github_comment_grants VALUES (?1,?2,?3,?4)",
            params![
                core as i64,
                key.batch,
                key.index,
                serde_json::to_string(&g)?
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn start_comment(
        &mut self,
        s: &mut Store,
        core: Actor,
        key: ActionKey,
    ) -> Result<bool> {
        ensure!(
            key.core == core && live(s, core),
            "GitHub comment Session is unavailable"
        );
        if self.comments.current.is_some() {
            return Ok(false);
        }
        let db = s.github_db();
        let Some(g) = grant(db, key)? else {
            return Ok(false);
        };
        if g.key() != key || !exact_head(db, &g)? {
            return Ok(false);
        }
        let Some(route) = self
            .routes
            .get(&(core, g.target.connection))
            .filter(|r| g.matches_route(r))
        else {
            return Ok(false);
        };
        let Some(auth) = route.token.clone() else {
            return Ok(false);
        };
        let api = route.binding.api.clone();
        let target = g.target;
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("dl-github-comment-preflight".into())
            .spawn(move || {
                let _ = tx.send(preflight(api, auth, target));
            })?;
        self.comments.last = None;
        self.comments.current = Some(Step::Reading(g, s.generation, route.identity.clone(), rx));
        Ok(true)
    }

    pub(crate) fn comment_progress(
        &self,
        core: Actor,
        key: ActionKey,
    ) -> Option<GithubCommentProgress> {
        if core != key.core {
            return None;
        }
        match self.comments.current.as_ref() {
            Some(Step::Reading(g, ..) | Step::Prepared(g, ..)) if g.key() == key => {
                Some(GithubCommentProgress::Preflight)
            }
            Some(Step::Sending(k, ..)) if *k == key => Some(GithubCommentProgress::Sending),
            Some(Step::Returned(completion)) if completion.key == key => {
                Some(GithubCommentProgress::Sending)
            }
            _ => self
                .comments
                .last
                .filter(|(k, _)| *k == key)
                .map(|(_, status)| status),
        }
    }

    /// Poll only the explicitly started exchange for this action. Status
    /// readers do not run this step: it may commit an issue permit and send.
    pub(crate) fn advance_comment(
        &mut self,
        s: &mut Store,
        core: Actor,
        key: ActionKey,
    ) -> Result<bool> {
        if !matches!(
            self.comment_progress(core, key),
            Some(GithubCommentProgress::Preflight | GithubCommentProgress::Sending)
        ) {
            return Ok(false);
        }
        self.comments.pump(s, &self.routes)
    }
}

#[derive(Default)]
pub(super) struct Runner {
    current: Option<Step>,
    last: Option<(ActionKey, GithubCommentProgress)>,
}

enum Step {
    Reading(Grant, u64, Arc<()>, mpsc::Receiver<Result<Prepared>>),
    Prepared(Grant, u64, Arc<()>, Prepared),
    Sending(ActionKey, u64, mpsc::Receiver<Completion>),
    Returned(Completion),
}

struct Prepared {
    target: GithubCommentTarget,
    post: url::Url,
    auth: HeaderValue,
    issue_url: String,
}

struct Completion {
    key: ActionKey,
    fence: u64,
    receipt: Option<(NoticePermit, Grant, u64)>,
}

impl Runner {
    pub(super) fn needs_pump(&self) -> bool {
        self.current.is_some()
    }

    pub(super) fn pump(
        &mut self,
        s: &mut Store,
        routes: &BTreeMap<(Actor, u64), Route>,
    ) -> Result<bool> {
        if let Some(Step::Returned(c)) = &self.current {
            if s.generation == c.fence {
                let db = s.github_db();
                let confirmed = if let Some((permit, grant, id)) = &c.receipt {
                    agent_routing::confirm_pull_comment(db, permit, grant, &id.to_string())?
                } else {
                    false
                };
                if !confirmed {
                    agent_routing::mark_notice_unknown(db, c.key, c.fence)?;
                }
            }
            self.last = Some((c.key, GithubCommentProgress::Finished));
            self.current = None;
            return Ok(true);
        }
        let Some(step) = self.current.take() else {
            return Ok(false);
        };
        self.current = match step {
            Step::Reading(g, generation, identity, rx) => match rx.try_recv() {
                Ok(Ok(prepared)) => Some(Step::Prepared(g, generation, identity, prepared)),
                Err(mpsc::TryRecvError::Empty) => {
                    self.current = Some(Step::Reading(g, generation, identity, rx));
                    return Ok(false);
                }
                _ => {
                    self.last = Some((g.key(), GithubCommentProgress::NotIssued));
                    None
                }
            },
            Step::Prepared(g, generation, identity, prepared) => {
                let key = g.key();
                let valid = live(s, key.core)
                    && s.generation == generation
                    && g.target == prepared.target
                    && routes
                        .get(&(key.core, g.target.connection))
                        .is_some_and(|route| {
                            Arc::ptr_eq(&route.identity, &identity) && g.matches_route(route)
                        });
                let permit = if valid {
                    match s
                        .agent_router(key.core)
                        .claim_pull_comment(key, generation, &g)
                    {
                        Ok(result) => result,
                        Err(e) => {
                            self.current = Some(Step::Prepared(g, generation, identity, prepared));
                            return Err(e);
                        }
                    }
                } else {
                    None
                };
                if let Some(permit) = permit {
                    let (tx, rx) = mpsc::channel();
                    match thread::Builder::new()
                        .name("dl-github-comment-post".into())
                        .spawn(move || {
                            let receipt = prepared.publish(&permit).ok().map(|id| (permit, g, id));
                            let _ = tx.send(Completion {
                                key,
                                fence: generation,
                                receipt,
                            });
                        }) {
                        Ok(_) => Some(Step::Sending(key, generation, rx)),
                        Err(_) => Some(Step::Returned(Completion {
                            key,
                            fence: generation,
                            receipt: None,
                        })),
                    }
                } else {
                    self.last = Some((key, GithubCommentProgress::NotIssued));
                    None
                }
            }
            Step::Sending(key, fence, rx) => match rx.try_recv() {
                Ok(completion) => Some(Step::Returned(completion)),
                Err(mpsc::TryRecvError::Empty) => {
                    self.current = Some(Step::Sending(key, fence, rx));
                    return Ok(false);
                }
                Err(mpsc::TryRecvError::Disconnected) => Some(Step::Returned(Completion {
                    key,
                    fence,
                    receipt: None,
                })),
            },
            Step::Returned(_) => unreachable!(),
        };
        Ok(true)
    }
}

fn agent() -> ureq::Agent {
    // New client per exchange, no redirects or reused connections for POST.
    ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into()
}

fn json_body(
    mut response: ureq::http::Response<ureq::Body>,
    status: u16,
    limit: u64,
) -> Result<Value> {
    ensure!(
        response.status().as_u16() == status,
        "Unexpected GitHub response status"
    );
    let mut data = Vec::new();
    response
        .body_mut()
        .with_config()
        .limit(limit)
        .reader()
        .read_to_end(&mut data)?;
    decode(&data)
}

// GET verifies identity, not a revision condition on the later POST.
fn preflight(api: url::Url, auth: HeaderValue, target: GithubCommentTarget) -> Result<Prepared> {
    let repo = target.repository;
    let pull = target.pull;
    let url = api.join(&format!("repositories/{repo}/pulls/{pull}"))?;
    let response = agent()
        .get(url.as_str())
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "Daat-Locus-GitHub-Comment")
        .header("authorization", &auth)
        .call()?;
    let pr = json_body(response, 200, 2 * 1024 * 1024)?;
    ensure!(
        positive(&pr["base"]["repo"]["id"])? == repo
            && positive(&pr["number"])? == pull
            && positive(&pr["id"])? == target.object,
        "GitHub PR no longer matches the approved target"
    );
    let issue_url = pr["issue_url"]
        .as_str()
        .filter(|url| (1..=2048).contains(&url.len()))
        .context("GitHub PR did not identify its issue")?
        .to_owned();
    let post = api.join(&format!("repositories/{repo}/issues/{pull}/comments"))?;
    Ok(Prepared {
        target,
        post,
        auth,
        issue_url,
    })
}

impl Prepared {
    fn publish(self, permit: &NoticePermit) -> Result<u64> {
        ensure!(
            permit.channel == Channel::PullComment && permit.kind != Notice::Progress,
            "Invalid GitHub comment permit"
        );
        let response = agent()
            .post(self.post.as_str())
            .header("accept", "application/vnd.github+json")
            .header("user-agent", "Daat-Locus-GitHub-Comment")
            .header("authorization", self.auth)
            .send_json(json!({"body":permit.text}))?;
        let reply = json_body(response, 201, 128 * 1024)?;
        ensure!(
            reply["issue_url"] == self.issue_url && reply["body"] == permit.text,
            "GitHub comment acknowledgement does not match the issued notice"
        );
        positive(&reply["id"])
    }
}

//! Owner-created GitHub event subscriptions, independent of chat operations.
use super::{Account, Binding, Ingress, PUBLIC_API, fetch, live, resolve_slug, valid_slug};
use crate::{Actor, agent_routing::Channel, store::Store, timer::utc_ms};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{sync::mpsc, thread};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS github_event_tasks(
 id INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, settings TEXT NOT NULL,
 paused INTEGER NOT NULL DEFAULT 0, since TEXT NOT NULL, next_ms INTEGER NOT NULL,
 page INTEGER, sweep_ms INTEGER, failure TEXT, revision INTEGER NOT NULL DEFAULT 1);
 CREATE INDEX IF NOT EXISTS github_event_tasks_due ON github_event_tasks(next_ms,id) WHERE paused=0;";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubPullFilter {
    All,
    Open,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubEventSettings {
    pub repository: String,
    pub filter: GithubPullFilter,
    pub interval_minutes: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubEventTask {
    pub id: u64,
    pub core: Actor,
    pub settings: GithubEventSettings,
    pub paused: bool,
    pub failed: bool,
}

const MINUTES: std::ops::RangeInclusive<u64> = 1..=1440;

pub(crate) fn list(db: &Connection) -> Result<Vec<GithubEventTask>> {
    let mut q = db.prepare_cached(
        "SELECT id,core,settings,paused,failure IS NOT NULL FROM github_event_tasks ORDER BY id LIMIT 128",
    )?;
    q.query_map([], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get::<_, String>(2)?,
            r.get(3)?,
            r.get(4)?,
        ))
    })?
    .map(|r| {
        let (id, core, settings, paused, failed) = r?;
        Ok(GithubEventTask {
            id,
            core,
            settings: serde_json::from_str(&settings)?,
            paused,
            failed,
        })
    })
    .collect()
}

pub(crate) fn save(
    s: &Store,
    id: Option<u64>,
    core: Actor,
    settings: GithubEventSettings,
) -> Result<()> {
    ensure!(
        s.foreground && s.active_session(core),
        "Select an active Session"
    );
    ensure!(
        valid_slug(&settings.repository)
            && MINUTES.contains(&settings.interval_minutes)
            && settings.message.len() <= 4096,
        "Invalid GitHub event task"
    );
    let now = utc_ms()?;
    let encoded = serde_json::to_string(&settings)?;
    let db = s.mcp_db();
    let since = "strftime('%Y-%m-%dT%H:%M:%SZ',?4/1000,'unixepoch')";
    if let Some(id) = id {
        let old = db
            .query_row(
                "SELECT settings FROM github_event_tasks WHERE id=?1",
                [id],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        let old: GithubEventSettings =
            serde_json::from_str(&old.context("GitHub event task no longer exists")?)?;
        let reset = old.repository != settings.repository || old.filter != settings.filter;
        ensure!(db.execute(&format!("UPDATE github_event_tasks SET core=?2,settings=?3,next_ms=?4,\
             since=CASE WHEN ?5 OR core<>?2 THEN {since} ELSE since END,page=NULL,sweep_ms=NULL,failure=NULL,revision=revision+1 WHERE id=?1"), params![id,core,encoded,now,reset])? == 1,
            "GitHub event task no longer exists");
    } else {
        ensure!(db.execute("INSERT INTO github_event_tasks(core,settings,since,next_ms) \
            SELECT ?1,?2,strftime('%Y-%m-%dT%H:%M:%SZ',?3/1000,'unixepoch'),?3 WHERE (SELECT count(*) FROM github_event_tasks)<128", params![core,encoded,now])? == 1,
            "Too many GitHub event tasks");
    }
    Ok(())
}

pub(crate) fn pause(s: &Store, id: u64, paused: bool) -> Result<bool> {
    ensure!(s.foreground, "GitHub event tasks require the active writer");
    Ok(s.mcp_db().execute("UPDATE github_event_tasks SET paused=?2,revision=revision+1,next_ms=?3,page=NULL,sweep_ms=NULL,failure=NULL,\
         since=CASE WHEN ?2=0 THEN strftime('%Y-%m-%dT%H:%M:%SZ',?3/1000,'unixepoch') ELSE since END WHERE id=?1 AND paused<>?2",
         params![id,paused,utc_ms()?])? == 1)
}

pub(crate) fn remove(s: &Store, id: u64) -> Result<bool> {
    ensure!(s.foreground, "GitHub event tasks require the active writer");
    Ok(s.mcp_db()
        .execute("DELETE FROM github_event_tasks WHERE id=?1", [id])?
        == 1)
}

type Page = (Vec<Ingress>, Option<u64>);
struct Ticket {
    id: u64,
    core: Actor,
    revision: u64,
    generation: u64,
    epoch: String,
    interval: u64,
    sweep: u64,
    rx: mpsc::Receiver<Result<Page>>,
}

#[derive(Default)]
pub(super) struct Runner {
    pending: Option<Ticket>,
}

impl Runner {
    pub(super) fn due(&self, s: &Store, signed_in: bool) -> bool {
        self.pending.is_some()
            || (signed_in
                && s.kernel.online()
                && utc_ms().ok().is_some_and(|now| {
                    let Ok(mut q) = s.mcp_db().prepare_cached(
                    "SELECT core FROM github_event_tasks WHERE paused=0 AND next_ms<=?1 LIMIT 128",
                ) else {
                    return false;
                };
                    q.query_map([now], |row| row.get(0))
                        .ok()
                        .is_some_and(|mut rows| {
                            rows.any(|row| row.is_ok_and(|core| s.active_session(core)))
                        })
                }))
    }

    pub(super) fn pump(&mut self, s: &mut Store, account: Option<&Account>) -> Result<bool> {
        let now = utc_ms()?;
        if let Some(ticket) = &self.pending {
            let scope = s
                .mcp_db()
                .query_row(
                    "SELECT core,revision,paused FROM github_event_tasks WHERE id=?1",
                    [ticket.id],
                    |r| {
                        Ok((
                            r.get::<_, Actor>(0)?,
                            r.get::<_, u64>(1)?,
                            r.get::<_, bool>(2)?,
                        ))
                    },
                )
                .optional()?;
            let current = scope == Some((ticket.core, ticket.revision, false))
                && live(s, ticket.core)
                && s.generation == ticket.generation
                && account.is_some_and(|a| a.epoch == ticket.epoch);
            if !current {
                self.pending = None;
                return Ok(false);
            }
            let result = match ticket.rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return Ok(false),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(anyhow::anyhow!("GitHub poll stopped"))
                }
            };
            let ticket = self.pending.take().unwrap();
            let (events, next, failed) = match result {
                Ok((events, next)) => (events, next, false),
                Err(e) => {
                    eprintln!("DL GitHub event task {}: {e}", ticket.id);
                    (vec![], None, true)
                }
            };
            let next_ms = if next.is_some() {
                now
            } else {
                now.saturating_add(ticket.interval * 60_000)
            };
            s.agent_router(ticket.core).ingest_github(events, |tx| {
                ensure!(tx.execute("UPDATE github_event_tasks SET next_ms=?2,page=?3,\
                    sweep_ms=CASE WHEN ?3 IS NULL THEN NULL ELSE ?5 END,\
                    since=CASE WHEN ?3 IS NULL AND NOT ?6 THEN max(since,strftime('%Y-%m-%dT%H:%M:%SZ',?7/1000,'unixepoch')) ELSE since END,\
                    failure=CASE WHEN ?6 THEN 'poll_failed' ELSE NULL END WHERE id=?1 AND revision=?4 AND paused=0",params![ticket.id,next_ms,next,ticket.revision,ticket.sweep,failed,ticket.sweep.saturating_sub(120_000)])? == 1,"Stale GitHub event task");
                Ok(())
            })?;
            return Ok(true);
        }
        let Some(account) = account.filter(|_| s.kernel.online()) else {
            return Ok(false);
        };
        let next = {
            let mut q = s.mcp_db().prepare_cached("SELECT id,core,settings,since,page,revision,sweep_ms FROM github_event_tasks WHERE paused=0 AND next_ms<=?1 ORDER BY next_ms,id LIMIT 128")?;
            let mut rows = q.query([now])?;
            let mut next = None;
            while let Some(r) = rows.next()? {
                let core = r.get::<_, Actor>(1)?;
                if s.active_session(core) {
                    next = Some((
                        r.get::<_, u64>(0)?,
                        core,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<u64>>(4)?,
                        r.get::<_, u64>(5)?,
                        r.get::<_, Option<u64>>(6)?,
                    ));
                    break;
                }
            }
            next
        };
        let Some((id, core, encoded, since, page, revision, sweep)) = next else {
            return Ok(false);
        };
        let settings: GithubEventSettings = serde_json::from_str(&encoded)?;
        let interval = settings.interval_minutes;
        let token = account.token.clone();
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("dl-github-event-task".into())
            .spawn(move || {
                let _ = tx.send((|| {
                    let repository = resolve_slug(&token, &settings.repository)?;
                    let binding = Binding {
                        core,
                        connection: id,
                        instance: 1,
                        repository,
                        api: url::Url::parse(PUBLIC_API)?,
                    };
                    let mut page = fetch(binding, Some(token), page)?;
                    let mut past_boundary = false;
                    page.events.retain_mut(|event| {
                        let Ok(body) =
                            serde_json::from_str::<serde_json::Value>(&event.trigger.content)
                        else {
                            return false;
                        };
                        if body["updated_at"]
                            .as_str()
                            .is_none_or(|date| date <= since.as_str())
                        {
                            past_boundary = true;
                            return false;
                        }
                        let state = body["state"].as_str();
                        if !match settings.filter {
                            GithubPullFilter::All => matches!(state, Some("open" | "closed")),
                            GithubPullFilter::Open => state == Some("open"),
                            GithubPullFilter::Closed => state == Some("closed"),
                        } {
                            return false;
                        }
                        event.trigger.source_id = "github-automation".into();
                        event.trigger.channel = Channel::Conversation;
                        if !settings.message.is_empty() {
                            event.trigger.content.clone_from(&settings.message);
                        }
                        true
                    });
                    Ok((page.events, if past_boundary { None } else { page.next }))
                })());
            })?;
        self.pending = Some(Ticket {
            id,
            core,
            revision,
            generation: s.generation,
            epoch: account.epoch.clone(),
            interval,
            sweep: sweep.unwrap_or(now),
            rx,
        });
        Ok(false)
    }
}

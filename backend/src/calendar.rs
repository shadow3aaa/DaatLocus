//! Read-only Google Calendar v3 incremental sync. Only a captured, bounded
//! page returns to the writer; OAuth access tokens stay in volatile routes.
use crate::{Actor, ThreadTopic, store::Store};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Read,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS calendar_bindings(
 core INTEGER NOT NULL, connection INTEGER NOT NULL, calendar_id TEXT NOT NULL,
 serial INTEGER NOT NULL DEFAULT 0, sync_token TEXT, page_token TEXT,
 PRIMARY KEY(core,connection), UNIQUE(core,calendar_id)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS calendar_observations(
 id INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, connection INTEGER NOT NULL,
 event_id TEXT NOT NULL, etag TEXT NOT NULL, UNIQUE(core,connection,event_id,etag));";
const INTERVAL: Duration = Duration::from_secs(60);
const PAGE: usize = 32;
const MAX_BODY: u64 = 1_048_576;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub calendar_id: String,
    /// Obtain independently with the Google Calendar `calendar.events.readonly` scope.
    pub access_token: String,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    pub core: Actor,
    pub connection: u64,
    pub calendar_id: String,
}

impl Binding {
    pub(crate) fn topic(&self) -> ThreadTopic {
        ThreadTopic {
            domain: "google-calendar".into(),
            key: self.calendar_id.clone(),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Cursor {
    serial: u64,
    sync: Option<String>,
    page: Option<String>,
}

pub(crate) struct Capture {
    pub binding: Binding,
    pub generation: u64,
    cursor: Cursor,
}

pub(crate) struct Event {
    id: String,
    etag: String,
    pub text: String,
}

pub(crate) enum Reply {
    More(String, Vec<Event>),
    Complete(String, Vec<Event>),
    Expired,
}

fn fits(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len())
}

pub(crate) fn bind(db: &Connection, b: &Binding) -> Result<()> {
    db.execute(
        "INSERT INTO calendar_bindings(core,connection,calendar_id) VALUES(?1,?2,?3)
        ON CONFLICT(core,connection) DO NOTHING",
        params![b.core, b.connection, b.calendar_id],
    )?;
    ensure!(
        cursor(db, b)?.is_some(),
        "Calendar connection is already bound to another calendar"
    );
    Ok(())
}

pub(crate) fn cursor(db: &Connection, b: &Binding) -> Result<Option<Cursor>> {
    Ok(db.query_row("SELECT serial,sync_token,page_token FROM calendar_bindings WHERE (core,connection,calendar_id)=(?1,?2,?3)",
        params![b.core,b.connection,b.calendar_id], |r| Ok(Cursor { serial:r.get(0)?,sync:r.get(1)?,page:r.get(2)? })).optional()?)
}

pub(crate) fn commit(
    db: &Connection,
    kernel: &crate::kernel::Kernel,
    capture: &Capture,
    reply: Reply,
) -> Result<Option<Report>> {
    let b = &capture.binding;
    let old = &capture.cursor;
    if cursor(db, b)?.as_ref() != Some(old) {
        return Ok(None);
    }
    let serial = old
        .serial
        .checked_add(1)
        .filter(|n| *n <= i64::MAX as u64)
        .context("Calendar cursor exhausted")?;
    let mut report = Report::default();
    let (sync_token, page, events) = match reply {
        Reply::More(token, events) => {
            ensure!(
                fits(&token, 4096) && old.page.as_ref() != Some(&token),
                "Invalid Calendar continuation"
            );
            report.more = true;
            (old.sync.as_deref(), Some(token), events)
        }
        Reply::Complete(token, events) => {
            ensure!(fits(&token, 4096), "Invalid Calendar sync token");
            return write_page(db, kernel, b, serial, Some(&token), None, events, report).map(Some);
        }
        Reply::Expired => {
            ensure!(
                old.sync.is_some() || old.page.is_some(),
                "Google rejected an initial Calendar scan"
            );
            report.more = true;
            report.resync = true;
            (None, None, Vec::new())
        }
    };
    write_page(
        db,
        kernel,
        b,
        serial,
        sync_token,
        page.as_deref(),
        events,
        report,
    )
    .map(Some)
}

fn write_page(
    db: &Connection,
    kernel: &crate::kernel::Kernel,
    b: &Binding,
    serial: u64,
    sync: Option<&str>,
    page: Option<&str>,
    events: Vec<Event>,
    mut report: Report,
) -> Result<Report> {
    ensure!(
        events.len() <= PAGE,
        "Calendar page exceeded its event limit"
    );
    for e in events {
        if db.execute(
            "INSERT INTO calendar_observations(core,connection,event_id,etag) VALUES (?1,?2,?3,?4)
            ON CONFLICT(core,connection,event_id,etag) DO NOTHING",
            params![b.core, b.connection, e.id, e.etag],
        )? != 0
        {
            let id = db.last_insert_rowid();
            if crate::agent_routing::stage_calendar(db, kernel, b, id, &e.text)? {
                report.admitted += 1;
            }
        }
    }
    db.execute("UPDATE calendar_bindings SET serial=?3,sync_token=?4,page_token=?5 WHERE (core,connection)=(?1,?2)",
        params![b.core,b.connection,serial,sync,page])?;
    Ok(report)
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub admitted: usize,
    pub more: bool,
    pub resync: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Status {
    Waiting,
    Running,
    Applied { report: Report },
    Failed { reason: String },
}

#[derive(Default)]
pub(crate) struct Calendar {
    routes: BTreeMap<(Actor, u64), Route>,
    after: Option<(Actor, u64)>,
    pending: Option<Pending>,
}

struct Route {
    binding: Binding,
    token: Arc<str>,
    due: Instant,
    status: Status,
}
struct Pending {
    capture: Capture,
    token: Arc<str>,
    receiver: mpsc::Receiver<Result<Reply>>,
}

impl Calendar {
    pub(crate) fn configure(
        &mut self,
        s: &mut Store,
        core: Actor,
        connection: u64,
        options: Option<Options>,
    ) -> Result<()> {
        if let Some(options) = options {
            ensure!(
                (1..=i64::MAX as u64).contains(&connection)
                    && fits(&options.calendar_id, 1024)
                    && options.calendar_id.bytes().all(|b| b.is_ascii_graphic())
                    && !matches!(options.calendar_id.as_str(), "primary" | "." | "..")
                    && fits(&options.access_token, 4096)
                    && options.access_token.bytes().all(|b| b.is_ascii_graphic()),
                "Expected an explicit Google calendar ID and OAuth access token"
            );
            let binding = Binding {
                core,
                connection,
                calendar_id: options.calendar_id,
            };
            s.bind_calendar(&binding)?;
            self.routes.insert(
                (core, connection),
                Route {
                    binding,
                    token: options.access_token.into(),
                    due: Instant::now(),
                    status: Status::Waiting,
                },
            );
        } else {
            self.routes.remove(&(core, connection));
        }
        Ok(())
    }

    pub(crate) fn status(&self, core: Actor, connection: u64) -> Option<Status> {
        self.routes
            .get(&(core, connection))
            .map(|route| route.status.clone())
    }

    pub(crate) fn needs_pump(&self, s: &Store) -> bool {
        self.pending.is_some()
            || (s.kernel.online()
                && self
                    .routes
                    .values()
                    .any(|r| s.active_session(r.binding.core) && r.due <= Instant::now()))
    }

    pub(crate) fn pump(&mut self, s: &mut Store, service: bool) -> Result<bool> {
        let mut changed = false;
        if let Some(p) = &self.pending {
            let key = (p.capture.binding.core, p.capture.binding.connection);
            let route = self.routes.get_mut(&key);
            let current = route
                .as_ref()
                .is_some_and(|r| Arc::ptr_eq(&r.token, &p.token))
                && s.generation == p.capture.generation
                && s.kernel.online()
                && s.active_session(key.0);
            let result = match p.receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return Ok(false),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(anyhow::anyhow!("Calendar poll stopped"))
                }
            };
            if let Some(route) = route.filter(|r| Arc::ptr_eq(&r.token, &p.token)) {
                route.due = Instant::now() + INTERVAL;
                route.status = if current {
                    match result.and_then(|reply| s.commit_calendar(&p.capture, reply, service)) {
                        Ok(Some(report)) => {
                            if report.more {
                                route.due = Instant::now();
                            }
                            Status::Applied { report }
                        }
                        Ok(None) => Status::Waiting,
                        Err(err) => Status::Failed {
                            reason: err.to_string(),
                        },
                    }
                } else {
                    route.due = Instant::now();
                    Status::Waiting
                };
            }
            self.pending = None;
            changed = true;
        }
        if !s.kernel.online() {
            return Ok(changed);
        }
        let now = Instant::now();
        let eligible = |(key, r): &(&(Actor, u64), &Route)| r.due <= now && s.active_session(key.0);
        let pick = self
            .routes
            .iter()
            .filter(eligible)
            .find(|(key, _)| self.after.is_none_or(|after| **key > after))
            .or_else(|| self.routes.iter().find(eligible))
            .map(|(key, _)| *key);
        if let Some(key) = pick {
            self.after = Some(key);
            let route = self
                .routes
                .get_mut(&key)
                .context("Calendar route disappeared")?;
            let durable = s
                .calendar_cursor(&route.binding)?
                .context("Calendar binding disappeared")?;
            let binding = route.binding.clone();
            let token = route.token.clone();
            let from = durable.clone();
            let (tx, receiver) = mpsc::channel();
            route.due = now + INTERVAL;
            match thread::Builder::new()
                .name("dl-calendar".into())
                .spawn(move || {
                    let _ = tx.send(fetch(&binding, &token, &from));
                }) {
                Ok(_) => {
                    route.status = Status::Running;
                    self.pending = Some(Pending {
                        capture: Capture {
                            binding: route.binding.clone(),
                            generation: s.generation,
                            cursor: durable,
                        },
                        token: route.token.clone(),
                        receiver,
                    });
                }
                Err(_) => {
                    route.status = Status::Failed {
                        reason: "Could not start Calendar poll".into(),
                    }
                }
            }
            changed = true;
        }
        Ok(changed)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GooglePage {
    next_page_token: Option<String>,
    next_sync_token: Option<String>,
    #[serde(default)]
    items: Vec<GoogleEvent>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GoogleEvent {
    id: String,
    etag: Option<String>,
    status: String,
    summary: Option<String>,
    start: Option<GoogleTime>,
    end: Option<GoogleTime>,
    recurring_event_id: Option<String>,
    original_start_time: Option<GoogleTime>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct GoogleTime {
    date: Option<String>,
    date_time: Option<String>,
    time_zone: Option<String>,
}

fn fetch(b: &Binding, token: &str, cursor: &Cursor) -> Result<Reply> {
    let mut url = url::Url::parse("https://www.googleapis.com/calendar/v3/calendars/")?;
    url.path_segments_mut()
        .map_err(|_| anyhow::anyhow!("Invalid Google Calendar API root"))?
        .pop_if_empty()
        .push(&b.calendar_id)
        .push("events");
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("maxResults","32").append_pair("singleEvents","false").append_pair("showDeleted","true")
            .append_pair("fields","nextPageToken,nextSyncToken,items(id,etag,status,summary,start,end,recurringEventId,originalStartTime)");
        if let Some(sync) = &cursor.sync {
            query.append_pair("syncToken", sync);
        }
        if let Some(page) = &cursor.page {
            query.append_pair("pageToken", page);
        }
    }
    let client: ureq::Agent = ureq::Agent::config_builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into();
    let mut response = match client
        .get(url.as_str())
        .header("Authorization", format!("Bearer {token}"))
        .call()
    {
        Ok(response) if response.status() == 200 => response,
        Err(ureq::Error::StatusCode(410)) => return Ok(Reply::Expired),
        Err(ureq::Error::StatusCode(code)) => anyhow::bail!("Google Calendar returned HTTP {code}"),
        _ => anyhow::bail!("Could not read from the Google Calendar HTTPS API"),
    };
    let mut bytes = Vec::new();
    response
        .body_mut()
        .with_config()
        .limit(MAX_BODY)
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Could not read the bounded Google Calendar page"))?;
    let GooglePage {
        next_page_token,
        next_sync_token,
        items,
    } = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("Invalid Google Calendar page"))?;
    ensure!(
        items.len() <= PAGE,
        "Calendar page exceeded its event limit"
    );
    let events = items
        .into_iter()
        .map(|row| {
            ensure!(
                fits(&row.id, 1024)
                    && row
                        .etag
                        .as_ref()
                        .map_or(row.status == "cancelled", |tag| fits(tag, 4096)),
                "Google Calendar event lacks a usable revision"
            );
            let mut text = serde_json::to_string(&row)?;
            if text.len() > 16384 {
                text.truncate(text.floor_char_boundary(16384));
            }
            Ok(Event {
                id: row.id,
                etag: row.etag.unwrap_or_default(),
                text,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    match (next_page_token, next_sync_token) {
        (Some(page), None) => Ok(Reply::More(page, events)),
        (None, Some(sync)) => Ok(Reply::Complete(sync, events)),
        _ => anyhow::bail!("Google Calendar page has ambiguous continuation"),
    }
}

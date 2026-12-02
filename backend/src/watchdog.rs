//! Independent observer; recovery can only fence and requeue a pure Worker turn.
use crate::{
    Phase, Request, deployment,
    kernel::{Call, Job, Kernel, Turn},
    remote_authority::Client,
};
use anyhow::{Result, ensure};
use ring::hmac;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

pub(crate) const PATH: &str = "/v1/watchdog";
const DOMAIN: &[u8] = b"Daat Locus watchdog observer v1";
const INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const MIN_STALL: Duration = Duration::from_secs(30);

/// Local evidence, never supplied by an observer or restored from disk.
pub(crate) struct Attempt {
    pub generation: u64,
    pub turn: Turn,
    started: Mutex<Option<Instant>>,
}

impl Attempt {
    pub(crate) fn new(generation: u64, turn: Turn) -> Self {
        Self {
            generation,
            turn,
            started: Mutex::new(None),
        }
    }

    pub(crate) fn begin(&self) -> Flight<'_> {
        *self.started.lock().unwrap() = Some(Instant::now());
        Flight(self)
    }

    // Hold this guard through the commit so transport completion cannot
    // change the evidence between the writer's check and the durable fence.
    pub(crate) fn started_for(
        &self,
        generation: u64,
        turn: Turn,
    ) -> Option<MutexGuard<'_, Option<Instant>>> {
        (self.generation == generation && self.turn == turn).then(|| self.started.lock().unwrap())
    }
}

pub(crate) struct Flight<'a>(&'a Attempt);

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        *self.0.started.lock().unwrap() = None;
    }
}

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS watchdog_enrollments(
 epoch INTEGER NOT NULL, core INTEGER NOT NULL, request TEXT NOT NULL, verifier BLOB NOT NULL,
 PRIMARY KEY(epoch,core,request,verifier)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS watchdog_alerts(
 id INTEGER PRIMARY KEY, epoch INTEGER NOT NULL, core INTEGER NOT NULL, request TEXT NOT NULL,
 view TEXT NOT NULL, action INTEGER NOT NULL, UNIQUE(epoch,core,request,view));
CREATE INDEX IF NOT EXISTS watchdog_recent_alerts ON watchdog_alerts(epoch,core,request,id);
CREATE TABLE IF NOT EXISTS watchdog_recovery_grants(
 epoch INTEGER NOT NULL, core INTEGER NOT NULL, request TEXT NOT NULL, verifier BLOB NOT NULL,
 PRIMARY KEY(epoch,core,request,verifier)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS watchdog_recoveries(
 core INTEGER NOT NULL, request TEXT NOT NULL, epoch INTEGER NOT NULL, turn_epoch INTEGER NOT NULL,
 PRIMARY KEY(core,request)) WITHOUT ROWID;";

/// Bearer for one request in one authority epoch. Not a controller lease.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub(crate) epoch: u64,
    pub(crate) request: Request,
    secret: [u8; 32],
}

pub(crate) fn enroll(
    db: &mut Connection,
    epoch: u64,
    request: Request,
    recover_background: bool,
) -> Result<Credential> {
    let secret = deployment::random()?;
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &secret), DOMAIN);
    let tx = db.transaction()?;
    let request_key = serde_json::to_string(&request)?;
    tx.execute(
        "INSERT INTO watchdog_enrollments VALUES(?1,?2,?3,?4)",
        params![epoch, request.core, request_key, tag.as_ref()],
    )?;
    if recover_background {
        tx.execute(
            "INSERT INTO watchdog_recovery_grants VALUES (?1,?2,?3,?4)",
            params![epoch, request.core, request_key, tag.as_ref()],
        )?;
    }
    tx.commit()?;
    Ok(Credential {
        epoch,
        request,
        secret,
    })
}

/// `None` denies the credential; `Some` says whether it also opted into recovery.
pub(crate) fn authenticate(db: &Connection, credential: &Credential) -> Result<Option<bool>> {
    use rusqlite::OptionalExtension;
    if deployment::sealed(db)? {
        return Ok(None);
    }
    if credential.epoch > i64::MAX as u64 || credential.request.core > i64::MAX as u64 {
        return Ok(None);
    }
    let key = hmac::Key::new(hmac::HMAC_SHA256, &credential.secret);
    let tag = hmac::sign(&key, DOMAIN);
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM watchdog_recovery_grants g WHERE (g.epoch,g.core,g.request,g.verifier)=(?1,?2,?3,?4))
        FROM watchdog_enrollments e JOIN execution_authority a ON a.id=1 AND a.epoch=e.epoch
        WHERE (e.epoch,e.core,e.request,e.verifier)=(?1,?2,?3,?4)",
        params![
            credential.epoch,
            credential.request.core,
            serde_json::to_string(&credential.request)?,
            tag.as_ref()
        ],
        |r| r.get(0),
    ).optional()?)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Activity {
    Finished,
    ExpectedWait,
    Queued,
    Running,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct View {
    generation: u64,
    activity: Activity,
    answers: u64,
    receipts: u64,
    #[serde(default)]
    pub(crate) turn: Option<Turn>,
}

pub(crate) fn view(
    db: &Connection,
    kernel: &Kernel,
    job: &Job,
    request: &Request,
    generation: u64,
    waiting_ready: bool,
    turn: Option<Turn>,
) -> Result<View> {
    let activity = match &job.phase {
        Phase::Finished(_) | Phase::Cancelled => Activity::Finished,
        Phase::Waiting(_) if !waiting_ready => Activity::ExpectedWait,
        Phase::Waiting(_) | Phase::Queued | Phase::Resumable(_) => Activity::Queued,
        Phase::Running => Activity::Running,
    };
    let start = Call {
        request: request.clone(),
        serial: 0,
        resource: 0,
        action: String::new(),
    };
    let mut receipts = kernel
        .confirmed
        .range(start..)
        .take_while(|(call, _)| &call.request == request)
        .count() as u64;
    let key = serde_json::to_string(request)?;
    let durable: u64 = db.query_row(
        "SELECT
        (SELECT count(*) FROM mcp_stdio_worker_bindings w JOIN mcp_stdio_calls c ON c.id=w.id
         WHERE (w.core,w.request)=(?1,?2) AND c.status=5) +
        (SELECT count(*) FROM device_tasks WHERE (core,request)=(?1,?2) AND stage=3)",
        params![request.core, key],
        |r| r.get(0),
    )?;
    receipts += durable;
    Ok(View {
        generation,
        activity,
        answers: job.answers.len() as u64,
        receipts,
        turn,
    })
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    None,
    Remind,
    Escalate,
    Requeued,
}

pub(crate) fn requeue_allowed(
    db: &Connection,
    kernel: &Kernel,
    request: &Request,
    turn: Turn,
) -> Result<bool> {
    let start = Call {
        request: request.clone(),
        serial: 0,
        resource: 0,
        action: String::new(),
    };
    if kernel
        .registered
        .range(start..)
        .take_while(|call| &call.request == request)
        .any(|call| !kernel.confirmed.contains_key(call))
    {
        return Ok(false);
    }
    let key = serde_json::to_string(request)?;
    Ok(db.query_row("SELECT NOT EXISTS(SELECT 1 FROM watchdog_recoveries WHERE (core,request)=(?1,?2))
        AND NOT EXISTS(SELECT 1 FROM mcp_stdio_calls WHERE (core,worker)=(?1,?3) AND status IN (1,3,4))
        AND NOT EXISTS(SELECT 1 FROM device_tasks WHERE (core,request)=(?1,?2) AND stage IN (0,1,2))
        AND NOT EXISTS(SELECT 1 FROM device_worker_grants WHERE (core,request)=(?1,?2))",
        params![request.core,key,turn.actor], |row| row.get(0))?)
}

pub(crate) fn consume_retry(db: &Connection, credential: &Credential, turn: Turn) -> Result<()> {
    db.execute(
        "INSERT INTO watchdog_recoveries(core,request,epoch,turn_epoch) VALUES (?1,?2,?3,?4)",
        params![
            credential.request.core,
            serde_json::to_string(&credential.request)?,
            credential.epoch,
            turn.epoch
        ],
    )?;
    Ok(())
}

pub(crate) fn record(
    db: &Connection,
    credential: &Credential,
    view: View,
    expected: View,
    requeue: bool,
) -> Result<Action> {
    if view != expected {
        return Ok(Action::None);
    }
    let (action, kind) = match view.activity {
        Activity::Queued => (Action::Remind, 1),
        Activity::Running if requeue => (Action::Requeued, 3),
        Activity::Running => (Action::Escalate, 2),
        _ => return Ok(Action::None),
    };
    deployment::enter_watchdog(db, credential.epoch)?;
    let inserted = db.execute(
        "INSERT INTO watchdog_alerts(epoch,core,request,view,action) VALUES(?1,?2,?3,?4,?5)
        ON CONFLICT(epoch,core,request,view) DO UPDATE SET action=excluded.action
        WHERE watchdog_alerts.action=2 AND excluded.action=3",
        params![
            credential.epoch,
            credential.request.core,
            serde_json::to_string(&credential.request)?,
            serde_json::to_string(&view)?,
            kind
        ],
    )?;
    Ok(if inserted == 1 { action } else { Action::None })
}

pub(crate) fn alerts(db: &Connection, epoch: u64, request: &Request) -> Result<Vec<Action>> {
    let mut query = db.prepare_cached("SELECT action FROM watchdog_alerts WHERE (epoch,core,request)=(?1,?2,?3) ORDER BY id DESC LIMIT 32")?;
    let rows = query.query_map(
        params![epoch, request.core, serde_json::to_string(request)?],
        |row| row.get::<_, u8>(0),
    )?;
    rows.map(|row| match row? {
        1 => Ok(Action::Remind),
        2 => Ok(Action::Escalate),
        3 => Ok(Action::Requeued),
        _ => anyhow::bail!("Invalid Watchdog disposition"),
    })
    .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Wire {
    pub credential: Credential,
    pub expected: Option<View>,
}

#[derive(Serialize)]
pub(crate) struct BorrowedWire<'a> {
    pub credential: &'a Credential,
    pub expected: Option<View>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Reply {
    Observation { view: View },
    Disposition { action: Action },
    Gone,
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeError {
    Denied,
    TimedOut,
    Unavailable,
    Failed,
}

/// Runs on a host independent of the authority. The writer chooses between
/// a deduplicated alert and a bounded, explicitly granted requeue.
pub fn run(endpoint: &str, credential: Credential, stall_seconds: u64) -> Result<()> {
    ensure!(
        (30..=86400).contains(&stall_seconds),
        "Stall window must be 30–86400 seconds"
    );
    let client = Client::new(endpoint)?;
    let stall = Duration::from_secs(stall_seconds);
    let mut baseline: Option<(View, Instant)> = None;
    let mut reported: Option<View> = None;
    let mut infra = None;
    loop {
        let response = client.watchdog_exchange(&BorrowedWire {
            credential: &credential,
            expected: None,
        });
        match response {
            Ok(Reply::Observation { view }) => {
                if infra.take().is_some() {
                    eprintln!("watchdog: authority reachable again");
                }
                if view.activity == Activity::Finished {
                    return Ok(());
                }
                if baseline.is_none_or(|(old, _)| old != view) {
                    baseline = Some((view, Instant::now()));
                    reported = None;
                }
                if matches!(view.activity, Activity::Queued | Activity::Running)
                    && baseline.is_some_and(|(_, since)| since.elapsed() >= stall)
                    && reported != Some(view)
                {
                    match client.watchdog_exchange(&BorrowedWire {
                        credential: &credential,
                        expected: Some(view),
                    }) {
                        Ok(Reply::Disposition { action }) => {
                            reported = Some(view);
                            match action {
                                Action::Remind => {
                                    eprintln!("watchdog: semantic reminder: task remains runnable")
                                }
                                Action::Escalate => eprintln!(
                                    "watchdog: semantic escalation: no durable progress observed"
                                ),
                                Action::None => (),
                                Action::Requeued => {
                                    eprintln!("watchdog: eligible background Worker requeued")
                                }
                            }
                        }
                        Ok(Reply::Gone) => return Ok(()),
                        Err(ProbeError::Denied) => {
                            anyhow::bail!("Watchdog credential is no longer current")
                        }
                        other => note_failure(other, &mut infra, &mut baseline),
                    }
                }
            }
            Ok(Reply::Gone) => return Ok(()),
            Err(ProbeError::Denied) => anyhow::bail!("Watchdog credential is no longer current"),
            other => note_failure(other, &mut infra, &mut baseline),
        }
        thread::sleep(INTERVAL);
    }
}

fn note_failure(
    response: Result<Reply, ProbeError>,
    previous: &mut Option<ProbeError>,
    baseline: &mut Option<(View, Instant)>,
) {
    *baseline = None;
    let outage = match response {
        Ok(Reply::Unavailable) => ProbeError::Unavailable,
        Err(reason) => reason,
        _ => ProbeError::Failed,
    };
    if *previous == Some(outage) {
        return;
    }
    *previous = Some(outage);
    let reason = match outage {
        ProbeError::TimedOut => "authority probe timed out",
        ProbeError::Unavailable => "authority or execution infrastructure unavailable",
        ProbeError::Failed => "authority probe failed",
        ProbeError::Denied => "authority denied probe",
    };
    eprintln!("watchdog: infrastructure escalation: {reason}");
}

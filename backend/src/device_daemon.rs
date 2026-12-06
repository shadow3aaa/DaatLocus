//! Durable device dispatch. The server never sends shell source or local paths.
use crate::{Actor, Request, agent_tool::McpCorrelation, deployment, kernel::Turn, terminal};
use anyhow::{Context, Result, ensure};
use ring::hmac;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

pub(crate) const PATH: &str = "/v1/device";
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS device_enrollments(
 epoch INTEGER NOT NULL, device INTEGER NOT NULL, core INTEGER NOT NULL, profile TEXT NOT NULL,
 revision INTEGER NOT NULL, verifier BLOB NOT NULL, PRIMARY KEY(epoch,device,core,profile,revision)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS device_tasks(
 id INTEGER PRIMARY KEY AUTOINCREMENT, epoch INTEGER NOT NULL, device INTEGER NOT NULL, core INTEGER NOT NULL,
 profile TEXT NOT NULL, revision INTEGER NOT NULL, request TEXT NOT NULL, stage INTEGER NOT NULL DEFAULT 0,
  nonce BLOB, deadline INTEGER, result TEXT, UNIQUE(core,request));
CREATE INDEX IF NOT EXISTS device_tasks_queue ON device_tasks(epoch,device,core,profile,revision,id) WHERE stage=0;
CREATE INDEX IF NOT EXISTS device_tasks_expiry ON device_tasks(epoch,device,core,profile,revision,deadline,id) WHERE stage=1;
CREATE INDEX IF NOT EXISTS device_tasks_due ON device_tasks(deadline,id) WHERE stage=1;
CREATE TABLE IF NOT EXISTS device_worker_grants(
 core INTEGER NOT NULL, request TEXT NOT NULL, worker INTEGER NOT NULL, epoch INTEGER NOT NULL,
 device INTEGER NOT NULL, profile TEXT NOT NULL, revision INTEGER NOT NULL,
 PRIMARY KEY(core,request)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS device_worker_grants_owner ON device_worker_grants(core,worker);
CREATE TABLE IF NOT EXISTS device_worker_runs(
 task_id INTEGER PRIMARY KEY REFERENCES device_tasks(id), core INTEGER NOT NULL, request TEXT NOT NULL,
 worker INTEGER NOT NULL, source_turn TEXT NOT NULL, correlation TEXT NOT NULL, UNIQUE(core,request));
CREATE INDEX IF NOT EXISTS device_worker_runs_owner ON device_worker_runs(core,worker);";

pub(crate) const WAIT_REASON: &str = "device-profile";
pub(crate) const TOOL_NAME: &str = "run_device_profile";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub device: u64,
    pub core: Actor,
    pub name: String,
    pub revision: u64,
}

impl Profile {
    pub(crate) fn valid(&self) -> bool {
        let valid = |id| (1..=i64::MAX as u64).contains(&id);
        valid(self.device)
            && valid(self.revision)
            && (1..=64).contains(&self.name.len())
            && self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }
}

/// One profile in one session and lease epoch. Keep the bearer private.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub(crate) profile: Profile,
    pub(crate) epoch: u64,
    pub(crate) secret: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub id: u64,
    pub request: Request,
    pub profile: Profile,
    pub epoch: u64,
    nonce: [u8; 32],
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Command {
    Claim,
    Check { ticket: Ticket },
    Settle { ticket: Ticket, result: String },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Wire<'a> {
    pub credential: std::borrow::Cow<'a, Credential>,
    pub command: Command,
}

impl Clone for Credential {
    fn clone(&self) -> Self {
        Self {
            profile: self.profile.clone(),
            epoch: self.epoch,
            secret: self.secret,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Reply {
    Waiting,
    Issued { ticket: Ticket },
    Current { yes: bool },
    Recorded { yes: bool },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Status {
    Registered,
    Issued,
    Unknown,
    Settled { result: String },
}

const DOMAIN: &[u8] = b"Daat Locus device enrollment v1";
const WINDOW_MS: u64 = 120_000;

pub(crate) fn enroll(db: &Connection, epoch: u64, profile: Profile) -> Result<Credential> {
    ensure!(profile.valid(), "Invalid device profile");
    let secret = deployment::random()?;
    let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &secret), DOMAIN);
    db.execute(
        "INSERT INTO device_enrollments VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            epoch,
            profile.device,
            profile.core as i64,
            profile.name,
            profile.revision,
            tag.as_ref()
        ],
    )?;
    Ok(Credential {
        profile,
        epoch,
        secret,
    })
}

pub(crate) fn register(db: &Connection, epoch: u64, p: &Profile, task: &Request) -> Result<u64> {
    ensure!(
        p.valid() && p.core == task.core,
        "Device task outside profile scope"
    );
    let request = serde_json::to_string(task)?;
    ensure!(
        !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM device_worker_grants WHERE core=?1 AND request=?2)",
            params![task.core, request],
            |r| r.get::<_, bool>(0)
        )?,
        "Device request has a Worker grant"
    );
    db.execute(
        "INSERT INTO device_tasks(epoch,device,core,profile,revision,request)
        SELECT epoch,device,core,profile,revision,?6 FROM device_enrollments
        WHERE (epoch,device,core,profile,revision)=(?1,?2,?3,?4,?5) ON CONFLICT DO NOTHING",
        params![epoch, p.device, p.core as i64, p.name, p.revision, request],
    )?;
    Ok(db.query_row(
        "SELECT id FROM device_tasks WHERE (device,core,profile,revision,request)=(?1,?2,?3,?4,?5)",
        params![p.device, p.core as i64, p.name, p.revision, request],
        |r| r.get(0),
    )?)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkerGrant {
    pub profile: Profile,
    pub epoch: u64,
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub grant: WorkerGrant,
    pub correlation: McpCorrelation,
}

pub(crate) fn authorize_worker(
    db: &Connection,
    p: &Profile,
    request: &Request,
    worker: Actor,
) -> Result<bool> {
    ensure!(
        p.valid() && p.core == request.core,
        "Device task outside profile scope"
    );
    let request = serde_json::to_string(request)?;
    Ok(db.execute(
        "INSERT INTO device_worker_grants
        SELECT e.core,?6,?5,e.epoch,e.device,e.profile,e.revision FROM device_enrollments e
        JOIN execution_authority a ON a.id=1 AND a.epoch=e.epoch
        WHERE (e.core,e.device,e.profile,e.revision)=(?1,?2,?3,?4)
          AND NOT EXISTS(SELECT 1 FROM device_tasks t WHERE t.core=e.core AND t.request=?6)
        ON CONFLICT DO NOTHING",
        params![p.core, p.device, p.name, p.revision, worker, request],
    )? == 1)
}

pub(crate) fn worker_grant(
    db: &Connection,
    request: &Request,
    worker: Actor,
) -> Result<Option<WorkerGrant>> {
    Ok(db.query_row("SELECT g.epoch,g.device,g.profile,g.revision FROM device_worker_grants g
        JOIN execution_authority a ON a.id=1 AND a.epoch=g.epoch
        JOIN device_enrollments e ON (e.epoch,e.device,e.core,e.profile,e.revision)=(g.epoch,g.device,g.core,g.profile,g.revision)
        WHERE (g.core,g.request,g.worker)=(?1,?2,?3)",
        params![request.core,serde_json::to_string(request)?,worker], |r| Ok(WorkerGrant {
            epoch:r.get(0)?, profile:Profile { core:request.core, device:r.get(1)?, name:r.get(2)?, revision:r.get(3)? }
        })).optional()?)
}

/// Called only inside the commit of WaitFor/EndTurn or a still-waiting Team's device slot.
pub(crate) fn schedule_worker(
    db: &Connection,
    request: &Request,
    turn: Turn,
    selection: &Selection,
) -> Result<i64> {
    ensure!(
        worker_grant(db, request, turn.actor)?.as_ref() == Some(&selection.grant),
        "Exact Worker device authorization is no longer available"
    );
    let p = &selection.grant.profile;
    let request = serde_json::to_string(request)?;
    db.execute("INSERT INTO device_tasks(epoch,device,core,profile,revision,request) VALUES (?1,?2,?3,?4,?5,?6)",
        params![selection.grant.epoch,p.device,p.core,p.name,p.revision,request])?;
    let id = db.last_insert_rowid();
    db.execute(
        "INSERT INTO device_worker_runs VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            id,
            p.core,
            request,
            turn.actor,
            serde_json::to_string(&turn)?,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    ensure!(
        db.execute(
            "DELETE FROM device_worker_grants WHERE (core,request,worker)=(?1,?2,?3)",
            params![p.core, request, turn.actor]
        )? == 1,
        "Device authorization was not consumed"
    );
    Ok(id)
}

pub(crate) enum Resume {
    Unknown(McpCorrelation),
    Receipt {
        correlation: McpCorrelation,
        result: String,
    },
}

impl Resume {
    pub(crate) fn observation(self) -> crate::mcp::WorkerReceipt {
        use serde_json::json;
        let (correlation, result, error) = match self {
            Self::Unknown(correlation) => (
                correlation,
                json!({"status":"unknown", "replayed":false, "message":"The device outcome could not be verified. Do not retry this operation; continue only with work that does not depend on it."}),
                true,
            ),
            Self::Receipt {
                correlation,
                result,
            } => (correlation, json!({"device_receipt":result}), false),
        };
        crate::mcp::WorkerReceipt {
            correlation,
            result,
            error,
            alias: TOOL_NAME.into(),
            arguments: json!({}),
        }
    }
}

pub(crate) fn resume(db: &Connection, request: &Request, source: Turn) -> Result<Option<Resume>> {
    resume_task(db, request, source, None)
}

pub(crate) fn resume_task(
    db: &Connection,
    request: &Request,
    source: Turn,
    task: Option<i64>,
) -> Result<Option<Resume>> {
    let row = db
        .query_row(
            "SELECT t.stage,t.result,r.correlation FROM device_worker_runs r
        JOIN device_tasks t ON (t.id,t.core,t.request)=(r.task_id,r.core,r.request)
        WHERE (r.core,r.request,r.worker,r.source_turn)=(?1,?2,?3,?4)
          AND (?5 IS NULL OR r.task_id=?5)
          AND (t.stage=2 OR (t.stage=3 AND t.nonce IS NOT NULL AND t.deadline IS NOT NULL))",
            params![
                request.core,
                serde_json::to_string(request)?,
                source.actor,
                serde_json::to_string(&source)?,
                task
            ],
            |r| {
                Ok((
                    r.get::<_, u8>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(stage, result, binding)| {
        Ok(if stage == 2 {
            Resume::Unknown(serde_json::from_str(&binding)?)
        } else {
            Resume::Receipt {
                correlation: serde_json::from_str(&binding)?,
                result: result.context("Missing confirmed device receipt")?,
            }
        })
    })
    .transpose()
}

pub(crate) fn waiting_turn(db: &Connection, id: u64) -> Result<Option<Turn>> {
    db.query_row(
        "SELECT source_turn FROM device_worker_runs WHERE task_id=?1",
        [id],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|turn| Ok(serde_json::from_str(&turn)?))
    .transpose()
}

pub(crate) fn worker_source(
    db: &Connection,
    request: &Request,
    worker: Actor,
) -> Result<Option<Turn>> {
    db.query_row(
        "SELECT source_turn FROM device_worker_runs r WHERE (core,request,worker)=(?1,?2,?3)
             AND NOT EXISTS(SELECT 1 FROM agent_team_device_slots x WHERE x.task_id=r.task_id)",
        params![request.core, serde_json::to_string(request)?, worker],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|turn| Ok(serde_json::from_str(&turn)?))
    .transpose()
}

pub(crate) fn remove_worker(db: &Connection, core: Actor, worker: Actor) -> Result<()> {
    db.execute(
        "DELETE FROM device_worker_grants WHERE core=?1 AND worker=?2",
        params![core, worker],
    )?;
    db.execute(
        "UPDATE device_tasks SET stage=2 WHERE stage IN (0,1) AND id IN
        (SELECT task_id FROM device_worker_runs WHERE core=?1 AND worker=?2)",
        params![core, worker],
    )?;
    Ok(())
}

fn now() -> Result<u64> {
    // Issued rows are retired on service boot before the first receipt can
    // arrive. No deadline from an old monotonic clock is ever used again.
    static START: OnceLock<Instant> = OnceLock::new();
    Ok(u64::try_from(
        START.get_or_init(Instant::now).elapsed().as_millis(),
    )?)
}

pub(crate) fn status(db: &Connection, id: u64) -> Result<Option<Status>> {
    let Some(id) = i64::try_from(id).ok() else {
        return Ok(None);
    };
    let now = now()?;
    let row = db
        .query_row(
            "SELECT stage,deadline,result FROM device_tasks WHERE id=?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, u8>(0)?,
                    r.get::<_, Option<u64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(stage, deadline, result)| {
        Ok(match stage {
            0 => Status::Registered,
            1 if deadline.is_some_and(|d| now < d) => Status::Issued,
            1 | 2 => Status::Unknown,
            3 => Status::Settled {
                result: result.context("Missing confirmed device receipt")?,
            },
            _ => anyhow::bail!("Invalid device task stage"),
        })
    })
    .transpose()
}

pub(crate) fn retire_issued(db: &Connection) -> Result<()> {
    db.execute("UPDATE device_tasks SET stage=2 WHERE stage=1", [])?;
    Ok(())
}

pub(crate) fn retire_for_handoff(db: &Connection) -> Result<()> {
    db.execute("UPDATE device_tasks SET stage=2 WHERE stage IN (0,1)", [])?;
    db.execute("DELETE FROM device_worker_grants", [])?;
    Ok(())
}

pub(crate) fn expiry_due(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM device_tasks WHERE stage=1 AND deadline<=?1)",
        [now()?],
        |r| r.get(0),
    )?)
}

pub(crate) fn retire_due(db: &Connection) -> Result<bool> {
    Ok(db.execute(
        "UPDATE device_tasks SET stage=2 WHERE id IN (SELECT id FROM device_tasks
        WHERE stage=1 AND deadline<=?1 ORDER BY deadline,id LIMIT 32)",
        [now()?],
    )? != 0)
}

pub(crate) fn execute(
    db: &mut Connection,
    credential: &Credential,
    command: Command,
    online: bool,
    live: impl Fn(&Connection, u64, &Request) -> Result<bool>,
    wake: impl FnOnce(&Connection, u64, &Request) -> Result<()>,
) -> Result<Option<Reply>> {
    let p = &credential.profile;
    if !p.valid() || credential.epoch > i64::MAX as u64 {
        return Ok(None);
    }
    let ep = credential.epoch;
    let tx = db.transaction()?;
    if deployment::sealed(&tx)? {
        return Ok(None);
    }
    // The authority epoch is checked inside the same transaction as issue or
    // settlement. The device is not given a controller lease or arbitrary SQL.
    let tag: Option<Vec<u8>> = tx.query_row("SELECT e.verifier FROM device_enrollments e JOIN execution_authority a
        ON a.id=1 AND a.epoch=e.epoch WHERE (e.epoch,e.device,e.core,e.profile,e.revision)=(?1,?2,?3,?4,?5)",
        params![ep,p.device,p.core as i64,p.name,p.revision], |r| r.get(0)).optional()?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, &credential.secret);
    if !tag.is_some_and(|tag| hmac::verify(&key, DOMAIN, &tag).is_ok()) {
        return Ok(None);
    }
    tx.execute("INSERT INTO temp.dl_request_scope SELECT workspace,epoch,kind,owner,verifier FROM execution_authority WHERE id=1 AND epoch=?1", [ep])?;
    let now = now()?;
    tx.execute(
        "UPDATE device_tasks SET stage=2 WHERE id IN (
        SELECT id FROM device_tasks WHERE (epoch,device,core,profile,revision)=(?1,?2,?3,?4,?5)
        AND stage=1 AND deadline<=?6 ORDER BY deadline,id LIMIT 32)",
        params![ep, p.device, p.core as i64, p.name, p.revision, now],
    )?;
    let reply = match command {
        Command::Claim if !online => Reply::Waiting,
        Command::Claim => {
            let row: Option<(u64,String)> = tx.query_row("SELECT id,request FROM device_tasks
               WHERE (epoch,device,core,profile,revision)=(?1,?2,?3,?4,?5) AND stage=0 ORDER BY id LIMIT 1",
               params![ep,p.device,p.core as i64,p.name,p.revision], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
            if let Some((id, request)) = row {
                let request: Request = serde_json::from_str(&request)?;
                if live(&tx, id, &request)? {
                    let nonce = deployment::random()?;
                    let deadline = now
                        .checked_add(WINDOW_MS)
                        .context("Device issue deadline exhausted")?;
                    ensure!(tx.execute("UPDATE device_tasks SET stage=1,nonce=?2,deadline=?3 WHERE id=?1 AND stage=0",
                        params![id,nonce.as_slice(),deadline])? == 1, "Device registration changed");
                    Reply::Issued {
                        ticket: Ticket {
                            id,
                            request,
                            profile: p.clone(),
                            epoch: ep,
                            nonce,
                        },
                    }
                } else {
                    tx.execute(
                        "UPDATE device_tasks SET stage=2 WHERE id=?1 AND stage=0",
                        [id],
                    )?;
                    Reply::Waiting
                }
            } else {
                Reply::Waiting
            }
        }
        Command::Check { ticket } => Reply::Current {
            yes: current(&tx, credential, &ticket, now)? && live(&tx, ticket.id, &ticket.request)?,
        },
        Command::Settle { ticket, result } => {
            ensure!(
                (1..=8192).contains(&result.len()),
                "Device receipt size is outside bounds"
            );
            let yes = current(&tx, credential, &ticket, now)?
                && live(&tx, ticket.id, &ticket.request)?
                && tx.execute(
                    "UPDATE device_tasks SET stage=3,result=?2 WHERE id=?1 AND stage=1",
                    params![ticket.id, result],
                )? == 1;
            if yes {
                wake(&tx, ticket.id, &ticket.request)?;
            }
            Reply::Recorded { yes }
        }
    };
    tx.commit()?;
    Ok(Some(reply))
}

fn current(db: &Connection, c: &Credential, t: &Ticket, now: u64) -> Result<bool> {
    if t.epoch != c.epoch || t.profile != c.profile || t.id > i64::MAX as u64 {
        return Ok(false);
    }
    let p = &c.profile;
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM device_tasks WHERE id=?1 AND epoch=?2 AND device=?3 AND core=?4
        AND profile=?5 AND revision=?6 AND request=?7 AND stage=1 AND nonce=?8 AND deadline>?9)",
        params![t.id,c.epoch,p.device,p.core as i64,p.name,p.revision,serde_json::to_string(&t.request)?,t.nonce.as_slice(),now], |r| r.get(0))?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalConfig {
    pub profile: Profile,
    /// Optional host-owned PEM CA for this authority only. Not a wire field.
    pub authority_ca: Option<PathBuf>,
    pub bash_image: PathBuf,
    pub workspace: PathBuf,
    #[serde(default)]
    pub runtime_reads: Vec<PathBuf>,
    pub command: String,
}

/// Sequential daemon: holds one nonpersistent ticket, and never retries a
/// launch. A rejected heartbeat, loss of contact or local timeout requests
/// stop via the existing sandbox adapter; none of those is a completion.
pub fn run(endpoint: &str, credential: Credential, config: LocalConfig) -> Result<()> {
    ensure!(
        config.profile.valid() && config.profile == credential.profile,
        "Credential does not match locally approved profile"
    );
    let access =
        terminal::Access::device(&config.bash_image, &config.workspace, config.runtime_reads)?;
    let command = terminal::device_invocation(config.command)?;
    let client =
        crate::remote_authority::Client::with_ca(endpoint, config.authority_ca.as_deref())?;
    let exchange = |command| {
        client.device_exchange(&Wire {
            credential: std::borrow::Cow::Borrowed(&credential),
            command,
        })
    };
    let mut terminal = terminal::Terminal::default();
    let result = run_loop(&exchange, &mut terminal, &access, &command, &credential);
    terminal.stop_device();
    result
}

fn run_loop(
    exchange: &impl Fn(Command) -> Result<Reply>,
    terminal: &mut terminal::Terminal,
    access: &terminal::Access,
    command: &terminal::Invocation,
    credential: &Credential,
) -> Result<()> {
    loop {
        let started = Instant::now();
        let ticket = match exchange(Command::Claim)? {
            Reply::Waiting => {
                thread::sleep(Duration::from_secs(2));
                continue;
            }
            Reply::Issued { ticket } => ticket,
            _ => anyhow::bail!("Unexpected device claim response"),
        };
        ensure!(
            ticket.epoch == credential.epoch
                && ticket.profile == credential.profile
                && ticket.request.core == credential.profile.core,
            "Device claim outside locally approved scope"
        );
        let check = |ticket: &Ticket| -> Result<()> {
            let command = Command::Check {
                ticket: Ticket {
                    id: ticket.id,
                    request: ticket.request.clone(),
                    profile: ticket.profile.clone(),
                    epoch: ticket.epoch,
                    nonce: ticket.nonce,
                },
            };
            ensure!(
                matches!(exchange(command)?, Reply::Current { yes: true }),
                "Device issue is no longer current"
            );
            ensure!(
                started.elapsed() < Duration::from_secs(60),
                "Local device execution deadline exceeded"
            );
            Ok(())
        };
        check(&ticket)?;
        let wait = terminal.invoke_device(access, ticket.epoch, &ticket.request, command)?;
        let mut next_check = Instant::now() + Duration::from_secs(2);
        let result = loop {
            ensure!(
                started.elapsed() < Duration::from_secs(60),
                "Local device execution deadline exceeded"
            );
            if Instant::now() >= next_check {
                check(&ticket)?;
                next_check = Instant::now() + Duration::from_secs(2);
            }
            if let Some(outcome) = terminal.poll_device(&wait)? {
                break serde_json::to_string(&outcome)?;
            }
            thread::sleep(Duration::from_millis(50));
        };
        ensure!(
            (1..=8192).contains(&result.len()),
            "Device receipt exceeds its byte budget"
        );
        ensure!(
            matches!(
                exchange(Command::Settle { ticket, result })?,
                Reply::Recorded { yes: true }
            ),
            "Device receipt was not settled"
        );
    }
}

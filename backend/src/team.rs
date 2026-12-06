//! Internal Team continuations, scoped to the original Worker request.
use crate::{
    Request,
    agent_tool::McpCorrelation,
    device_daemon as device,
    dispatch_route::Origin,
    kernel::{Actor, Kernel, Phase, SessionStatus, Turn},
    mcp::WorkerReceipt,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const ALIAS: &str = "create_team";
pub(crate) const WAIT_REASON: &str = "team";
pub(crate) const MAX_MEMBERS: usize = 8;
pub(crate) const MAX_PARALLEL: usize = 4;
pub(crate) const MAX_GOAL: usize = 4096;
pub(crate) const MAX_RESULT: usize = 4096;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agent_teams(
 id INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, request TEXT NOT NULL,
 worker INTEGER NOT NULL, source TEXT NOT NULL, correlation TEXT NOT NULL,
  UNIQUE(core,request,worker,source), UNIQUE(core,request,worker,correlation));
CREATE TABLE IF NOT EXISTS agent_team_members(
 team INTEGER NOT NULL REFERENCES agent_teams(id), member INTEGER NOT NULL,
 goal TEXT NOT NULL, result TEXT, PRIMARY KEY(team,member)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS agent_team_device_slots(
 team INTEGER PRIMARY KEY REFERENCES agent_teams(id), member INTEGER NOT NULL, grant_body TEXT NOT NULL,
 task_id INTEGER UNIQUE REFERENCES device_tasks(id), FOREIGN KEY(team,member) REFERENCES agent_team_members(team,member));";

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    let legacy: bool = db.query_row(
        "SELECT NOT EXISTS(
        SELECT 1 FROM pragma_index_list('agent_teams') i, pragma_index_info(i.name) c
        WHERE i.origin='u' AND c.name='source')",
        [],
        |r| r.get(0),
    )?;
    if legacy {
        db.execute_batch(
            "ALTER TABLE agent_team_device_slots RENAME TO legacy_team_slots;
            ALTER TABLE agent_team_members RENAME TO legacy_team_members;
            ALTER TABLE agent_teams RENAME TO legacy_teams;",
        )?;
        db.execute_batch(SCHEMA)?;
        db.execute_batch(
            "INSERT INTO agent_teams SELECT * FROM legacy_teams;
            INSERT INTO agent_team_members SELECT * FROM legacy_team_members;
            INSERT INTO agent_team_device_slots SELECT * FROM legacy_team_slots;
            DROP TABLE legacy_team_slots;
            DROP TABLE legacy_team_members;
            DROP TABLE legacy_teams;",
        )?;
    }
    db.execute_batch("CREATE INDEX IF NOT EXISTS agent_team_pending ON agent_team_members(team,member) WHERE result IS NULL;")?;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub goals: Vec<String>,
    pub device: Option<(u32, device::WorkerGrant)>,
    pub correlation: McpCorrelation,
}

pub(crate) fn arguments(
    value: &Value,
    offer: Option<&device::WorkerGrant>,
) -> Result<(Vec<String>, Option<(u32, device::WorkerGrant)>)> {
    let object = crate::agent_tool::native_object(value, &["goal", "goals", "device_member"])?;
    let items = crate::agent_tool::goal_items(object)?;
    ensure!(
        (1..=MAX_MEMBERS).contains(&items.len()),
        "Expected one to eight Team goals"
    );
    let goals = items
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .context("Each Team goal must be text")
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        valid_goals(&goals),
        "Expected one to eight bounded Team goals"
    );
    let device = if let Some(member) = object.get("device_member") {
        let member = member
            .as_u64()
            .filter(|&n| (1..=goals.len() as u64).contains(&n))
            .context("Invalid Team device member ordinal")? as u32;
        let Some(grant) = offer else {
            anyhow::bail!("Device profile was not offered to the parent Worker");
        };
        Some((member, grant.clone()))
    } else {
        None
    };
    Ok((goals, device))
}

pub(crate) fn schema(device: bool) -> Value {
    let goal = json!({"type":"string","minLength":1,"maxLength":MAX_GOAL});
    let goals = crate::agent_tool::array_first(Some(MAX_MEMBERS), goal.clone(), [goal]);
    let mut schema = json!({"type":"object","properties":{"goal":goals},
        "required":["goal"],"additionalProperties":false});
    if device {
        schema["properties"]["device_member"] = json!({"type":"integer","minimum":1,"maximum":MAX_MEMBERS,
        "description":"Optional one-based goal index allowed to use the parent’s one approved read-only device profile"});
    }
    schema
}

fn valid_goals(goals: &[String]) -> bool {
    (1..=MAX_MEMBERS).contains(&goals.len())
        && goals.iter().all(|g| (1..=MAX_GOAL).contains(&g.len()))
}

/// All authority checks use the parent's scope. Members have no Actor IDs.
pub(crate) fn live(kernel: &Kernel, request: &Request, worker: Actor) -> bool {
    if request.children.is_empty()
        || kernel.workers.get(&worker) != Some(&request.core)
        || !kernel
            .session_records
            .get(&request.core)
            .is_some_and(|s| s.status == SessionStatus::Active)
        || kernel.superseded(request)
        || !kernel.jobs.get(request).is_some_and(|j| j.actor == worker)
    {
        return false;
    }
    let mut id = request.clone();
    loop {
        if kernel.intents.contains(&id) || !kernel.jobs.get(&id).is_some_and(|j| j.phase.live()) {
            return false;
        }
        let Some(parent) = id.parent() else {
            return true;
        };
        id = parent;
    }
}

pub(crate) fn waiting(kernel: &Kernel, request: &Request, source: Turn) -> bool {
    kernel.online()
        && live(kernel, request, source.actor)
        && kernel.jobs.get(request).is_some_and(|j| {
            j.slot == source.slot
                && matches!((&j.phase, &j.wait), (Phase::Waiting(reason), Some((turn, why)))
            if reason == WAIT_REASON && why == reason && *turn == source)
        })
}

pub(crate) fn conflicts(
    db: &Connection,
    request: &Request,
    source: Turn,
    correlation: &McpCorrelation,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_teams WHERE (core,request,worker)=(?1,?2,?3) AND (source=?4 OR correlation=?5))",
        params![request.core, serde_json::to_string(request)?, source.actor, serde_json::to_string(&source)?, serde_json::to_string(correlation)?],
        |r| r.get(0),
    )?)
}

pub(crate) fn create(
    db: &Connection,
    request: &Request,
    source: Turn,
    selection: &Selection,
) -> Result<()> {
    ensure!(valid_goals(&selection.goals), "Invalid Team goals");
    db.execute(
        "INSERT INTO agent_teams(core,request,worker,source,correlation) VALUES (?1,?2,?3,?4,?5)",
        params![
            request.core,
            serde_json::to_string(request)?,
            source.actor,
            serde_json::to_string(&source)?,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    let id = db.last_insert_rowid();
    let mut insert =
        db.prepare_cached("INSERT INTO agent_team_members(team,member,goal) VALUES (?1,?2,?3)")?;
    for (index, goal) in selection.goals.iter().enumerate() {
        insert.execute(params![id, index + 1, goal])?;
    }
    if let Some((member, grant)) = &selection.device {
        ensure!(
            device::worker_grant(db, request, source.actor)?.as_ref() == Some(grant),
            "Team requires the exact current Worker device grant"
        );
        db.execute(
            "INSERT INTO agent_team_device_slots(team,member,grant_body) VALUES (?1,?2,?3)",
            params![id, member, serde_json::to_string(grant)?],
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct MemberId(i64, u32);

pub(crate) struct Ticket {
    pub id: MemberId,
    pub generation: u64,
    pub request: Request,
    pub source: Turn,
}

pub(crate) fn next(
    db: &Connection,
    kernel: &Kernel,
    generation: u64,
    after: Option<MemberId>,
    busy: impl Fn(MemberId) -> bool,
) -> Result<Option<(Ticket, String, Origin)>> {
    let mut query = db.prepare_cached(
        "SELECT m.team,m.member,t.request,t.source,m.goal,t.correlation,t.core,t.worker FROM agent_team_members m
         JOIN agent_teams t ON t.id=m.team WHERE m.result IS NULL AND (m.team,m.member)>(?1,?2)
         AND NOT EXISTS(SELECT 1 FROM agent_team_device_slots x JOIN device_tasks d ON d.id=x.task_id
             WHERE (x.team,x.member)=(m.team,m.member) AND d.stage IN (0,1))
        ORDER BY m.team,m.member",
    )?;
    let MemberId(team, member) = after.unwrap_or(MemberId(0, 0));
    let mut rows = query.query(params![team, member])?;
    while let Some(row) = rows.next()? {
        let id = MemberId(row.get(0)?, row.get(1)?);
        if busy(id) {
            continue;
        }
        let request: Request = serde_json::from_str(&row.get::<_, String>(2)?)?;
        let source: Turn = serde_json::from_str(&row.get::<_, String>(3)?)?;
        if waiting(kernel, &request, source) {
            let origin = if row.get::<_, u64>(6).ok() == Some(request.core)
                && row.get::<_, u64>(7).ok() == Some(source.actor)
            {
                row.get::<_, String>(5)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<McpCorrelation>(&raw).ok())
                    .map_or(Origin::Unknown, |correlation| {
                        Origin::Native(correlation.binding)
                    })
            } else {
                Origin::Unknown
            };
            return Ok(Some((
                Ticket {
                    id,
                    generation,
                    request,
                    source,
                },
                row.get(4)?,
                origin,
            )));
        }
    }
    Ok(None)
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "text", rename_all = "snake_case")]
pub(crate) enum MemberResult {
    Finished(String),
    Failed,
    DeviceReceipt(String),
    DeviceUnknown,
}

pub(crate) enum DeviceStep {
    NoTool,
    Offer(device::WorkerGrant),
    Wait,
    Result(MemberResult),
}

pub(crate) fn device_step(db: &Connection, ticket: &Ticket) -> Result<DeviceStep> {
    let MemberId(team, member) = ticket.id;
    let slot = db.query_row("SELECT x.grant_body,x.task_id FROM agent_team_device_slots x
        JOIN agent_team_members m ON (m.team,m.member)=(x.team,x.member) JOIN agent_teams t ON t.id=x.team
        WHERE (x.team,x.member,t.core,t.request,t.worker,t.source)=(?1,?2,?3,?4,?5,?6) AND m.result IS NULL",
        params![team,member,ticket.request.core,serde_json::to_string(&ticket.request)?,ticket.source.actor,serde_json::to_string(&ticket.source)?],
        |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<i64>>(1)?))).optional()?;
    let Some((grant, task)) = slot else {
        return Ok(DeviceStep::NoTool);
    };
    if let Some(task) = task {
        let resume = device::resume_task(db, &ticket.request, ticket.source, Some(task))?;
        return Ok(match resume {
            None => DeviceStep::Wait,
            Some(device::Resume::Unknown(_)) => DeviceStep::Result(MemberResult::DeviceUnknown),
            Some(device::Resume::Receipt { result, .. }) => {
                DeviceStep::Result(MemberResult::DeviceReceipt(result))
            }
        });
    }
    let grant = serde_json::from_str(&grant)?;
    Ok(
        if device::worker_grant(db, &ticket.request, ticket.source.actor)?.as_ref() == Some(&grant)
        {
            DeviceStep::Offer(grant)
        } else {
            DeviceStep::NoTool
        },
    )
}

pub(crate) fn schedule_device(
    db: &Connection,
    ticket: &Ticket,
    selection: &device::Selection,
) -> Result<bool> {
    if !matches!(device_step(db,ticket)?,DeviceStep::Offer(grant) if grant == selection.grant) {
        return Ok(false);
    }
    let id = device::schedule_worker(db, &ticket.request, ticket.source, selection)?;
    let MemberId(team, member) = ticket.id;
    ensure!(db.execute("UPDATE agent_team_device_slots SET task_id=?3 WHERE (team,member)=(?1,?2) AND task_id IS NULL",
        params![team,member,id])? == 1, "Team device slot has changed");
    Ok(true)
}

pub(crate) fn device_linked(db: &Connection, task: u64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_team_device_slots WHERE task_id=?1)",
        [task],
        |r| r.get(0),
    )?)
}

impl MemberResult {
    pub(crate) fn finished(text: String) -> Self {
        if (1..=MAX_RESULT).contains(&text.len()) {
            Self::Finished(text)
        } else {
            Self::Failed
        }
    }
}

pub(crate) fn settle(db: &Connection, ticket: &Ticket, result: &MemberResult) -> Result<()> {
    let matches_source = match device_step(db, ticket)? {
        DeviceStep::Result(durable) => &durable == result,
        DeviceStep::Wait => false,
        DeviceStep::NoTool | DeviceStep::Offer(_) => {
            matches!(result, MemberResult::Finished(_) | MemberResult::Failed)
        }
    };
    if !matches_source {
        return Ok(());
    }
    let MemberId(team, member) = ticket.id;
    db.execute("UPDATE agent_team_members SET result=?3 WHERE (team,member)=(?1,?2) AND result IS NULL
        AND EXISTS(SELECT 1 FROM agent_teams WHERE (id,core,request,worker,source)=(?1,?4,?5,?6,?7))",
        params![team,member,serde_json::to_string(result)?,ticket.request.core,serde_json::to_string(&ticket.request)?,
            ticket.source.actor,serde_json::to_string(&ticket.source)?])?;
    Ok(())
}

pub(crate) fn ready(db: &Connection, request: &Request, source: Turn) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_teams t
        WHERE (t.core,t.request,t.worker,t.source)=(?1,?2,?3,?4)
        AND NOT EXISTS(SELECT 1 FROM agent_team_members m WHERE m.team=t.id AND m.result IS NULL))",
        params![
            request.core,
            serde_json::to_string(request)?,
            source.actor,
            serde_json::to_string(&source)?
        ],
        |r| r.get(0),
    )?)
}

pub(crate) fn receipts(
    db: &Connection,
    request: &Request,
    worker: Actor,
) -> Result<Vec<WorkerReceipt>> {
    let mut headers = db.prepare_cached(
        "SELECT id,correlation FROM agent_teams WHERE (core,request,worker)=(?1,?2,?3) ORDER BY id",
    )?;
    let mut rows = headers.query(params![
        request.core,
        serde_json::to_string(request)?,
        worker
    ])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.extend(receipt(db, row.get(0)?, &row.get::<_, String>(1)?)?);
    }
    Ok(out)
}

fn receipt(db: &Connection, team: i64, correlation: &str) -> Result<Option<WorkerReceipt>> {
    let mut query = db.prepare_cached(
        "SELECT member,goal,result FROM agent_team_members WHERE team=?1 ORDER BY member",
    )?;
    let mut rows = query.query([team])?;
    let mut goals = Vec::new();
    let mut results = Vec::new();
    while let Some(row) = rows.next()? {
        let Some(result) = row.get::<_, Option<String>>(2)? else {
            return Ok(None);
        };
        let member = row.get::<_, u32>(0)?;
        let result: MemberResult = serde_json::from_str(&result)?;
        goals.push(row.get::<_, String>(1)?);
        results.push(json!({"member":member,"result":result}));
    }
    let member: Option<u32> = db
        .query_row(
            "SELECT member FROM agent_team_device_slots WHERE team=?1",
            [team],
            |r| r.get(0),
        )
        .optional()?;
    let mut arguments = json!({"goals":goals});
    if let Some(member) = member {
        arguments["device_member"] = json!(member);
    }
    Ok(Some(WorkerReceipt {
        correlation: serde_json::from_str(correlation)?,
        alias: ALIAS.into(),
        arguments,
        result: json!({"members":results}),
        error: false,
    }))
}

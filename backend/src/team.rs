//! Internal Team continuations, scoped to the original Worker request.
use crate::{
    Request,
    agent_tool::McpCorrelation,
    dispatch_route::Origin,
    kernel::{Actor, Kernel, Phase, SessionStatus, Turn},
    mcp::WorkerReceipt,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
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
CREATE INDEX IF NOT EXISTS agent_team_pending ON agent_team_members(team,member) WHERE result IS NULL;";

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Selection {
    pub goals: Vec<String>,
    pub correlation: McpCorrelation,
}

pub(crate) fn arguments(value: &Value) -> Result<Vec<String>> {
    let object = crate::agent_tool::native_object(value)?;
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
    Ok(goals)
}

pub(crate) fn schema() -> Value {
    let goal = json!({"type":"string","minLength":1,"maxLength":MAX_GOAL});
    let goals = crate::agent_tool::array_first(Some(MAX_MEMBERS), goal.clone(), [goal]);
    json!({"type":"object","properties":{"goal":goals},
        "required":["goal"],"additionalProperties":true})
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

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", content = "text", rename_all = "snake_case")]
pub(crate) enum MemberResult {
    Finished(String),
    Failed,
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
    Ok(Some(WorkerReceipt {
        correlation: serde_json::from_str(correlation)?,
        alias: ALIAS.into(),
        arguments: json!({"goals":goals}),
        result: json!({"members":results}),
        error: false,
    }))
}

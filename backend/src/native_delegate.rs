use crate::{
    Request,
    agent_tool::{McpCorrelation, McpProviderBinding},
    kernel::{Actor, Kernel, Phase, Turn},
    mcp::WorkerReceipt,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const ALIAS: &str = "dl_delegate";
pub(crate) const PARALLEL_ALIAS: &str = "dl_delegate_parallel";
pub(crate) const MAX_GOAL: usize = 16384;
const MIN_GOALS: usize = 2;
const MAX_GOALS: usize = 8;
pub(crate) const MAX_PER_REQUEST: usize = 8;
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_worker_delegations(
 core INTEGER NOT NULL, parent TEXT NOT NULL, source_epoch INTEGER NOT NULL, worker INTEGER NOT NULL,
 child TEXT NOT NULL, goal TEXT NOT NULL, correlation TEXT NOT NULL,
 PRIMARY KEY(core,parent,source_epoch), UNIQUE(core,parent,worker,correlation)) WITHOUT ROWID;";

#[derive(Debug)]
pub(crate) struct Selection {
    pub goals: Goals,
    pub correlation: McpCorrelation,
}

#[derive(Debug)]
pub(crate) enum Goals {
    Single(String),
    Parallel(Vec<String>),
}

impl Goals {
    pub fn items(&self) -> &[String] {
        match self {
            Self::Single(goal) => std::slice::from_ref(goal),
            Self::Parallel(goals) => goals,
        }
    }

    pub fn valid(&self) -> bool {
        (!matches!(self, Self::Parallel(goals) if !(MIN_GOALS..=MAX_GOALS).contains(&goals.len())))
            && self
                .items()
                .iter()
                .all(|goal| (1..=MAX_GOAL).contains(&goal.len()))
    }
}

pub(crate) fn parallel_schema() -> Value {
    json!({"type":"object","required":["goals"],"additionalProperties":false,"properties":{"goals":{
        "type":"array","minItems": MIN_GOALS,"maxItems": MAX_GOALS,
        "items":{"type":"string","minLength":1,"maxLength":MAX_GOAL}}}})
}

pub(crate) fn parse_parallel(value: Value) -> Result<Goals> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        goals: Vec<String>,
    }
    let goals = Goals::Parallel(serde_json::from_value::<Args>(value)?.goals);
    ensure!(
        goals.valid(),
        "Expected two to eight bounded delegation goals"
    );
    Ok(goals)
}

// Existing rows encode a request object; a batch encodes a request array.
// Both shapes share the same per-turn and Provider correlation constraints.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Children {
    Single(Request),
    Parallel(Vec<Request>),
}

pub(crate) fn available(
    db: &Connection,
    parent: &Request,
    source: Turn,
    selection: Option<&Selection>,
) -> Result<bool> {
    let parent_key = serde_json::to_string(parent)?;
    let correlation = selection
        .map(|s| serde_json::to_string(&s.correlation))
        .transpose()?;
    let (used, duplicate): (usize, bool) = db.query_row(
        "SELECT count(*),
        COALESCE(MAX(source_epoch=?3 OR (worker=?4 AND correlation=?5)),0)
        FROM native_worker_delegations WHERE (core,parent)=(?1,?2)",
        params![
            parent.core,
            parent_key,
            source.epoch,
            source.actor,
            correlation
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(used < MAX_PER_REQUEST && !duplicate)
}

pub(crate) fn bind(
    db: &Connection,
    parent: &Request,
    source: Turn,
    children: &[Request],
    selection: &Selection,
) -> Result<()> {
    ensure!(
        available(db, parent, source, Some(selection))?,
        "The delegation call is no longer available"
    );
    let (children, goal) = match (&selection.goals, children) {
        (Goals::Single(goal), [child]) => (Children::Single(child.clone()), goal.clone()),
        (Goals::Parallel(goals), children) if goals.len() == children.len() => (
            Children::Parallel(children.to_vec()),
            serde_json::to_string(goals)?,
        ),
        _ => anyhow::bail!("Delegation child count does not match the goals"),
    };
    db.execute(
        "INSERT INTO native_worker_delegations VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            parent.core,
            serde_json::to_string(parent)?,
            source.epoch,
            source.actor,
            serde_json::to_string(&children)?,
            goal,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    Ok(())
}

pub(crate) fn receipts(
    db: &Connection,
    kernel: &Kernel,
    parent: &Request,
    worker: Actor,
) -> Result<Vec<(Vec<Request>, WorkerReceipt)>> {
    let mut query = db.prepare_cached(
        "SELECT child,goal,correlation FROM native_worker_delegations
        WHERE (core,parent,worker)=(?1,?2,?3) ORDER BY source_epoch",
    )?;
    let mut rows = query.query(params![parent.core, serde_json::to_string(parent)?, worker])?;
    let mut results = Vec::new();
    while let Some(row) = rows.next()? {
        let children: Children = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let goal: String = row.get(1)?;
        let (ids, alias, arguments, parallel) = match children {
            Children::Single(child) => (vec![child], ALIAS, json!({"goal":goal}), false),
            Children::Parallel(ids) => {
                let goals: Vec<String> = serde_json::from_str(&goal)?;
                ensure!(
                    goals.len() == ids.len() && Goals::Parallel(goals.clone()).valid(),
                    "Invalid durable delegation batch"
                );
                (ids, PARALLEL_ALIAS, json!({"goals":goals}), true)
            }
        };
        let mut joined = Vec::with_capacity(ids.len());
        let mut error = false;
        for child in &ids {
            ensure!(
                child.parent().as_ref() == Some(parent),
                "Invalid durable delegation child"
            );
            let phase = &kernel
                .jobs
                .get(child)
                .context("Missing durable delegated task")?
                .phase;
            if phase.live() {
                break;
            }
            error |= matches!(
                phase,
                Phase::Cancelled | Phase::Finished(crate::Outcome::Failure(_))
            );
            joined.push(json!({"request":child,"phase":phase}));
        }
        if joined.len() != ids.len() {
            continue;
        }
        let result = if parallel {
            json!({"children":joined})
        } else {
            joined.remove(0)
        };
        results.push((
            ids,
            WorkerReceipt {
                correlation: serde_json::from_str(&row.get::<_, String>(2)?)?,
                alias: alias.into(),
                arguments,
                result,
                error,
            },
        ));
    }
    Ok(results)
}

pub(crate) fn child_binding(
    db: &Connection,
    parent: &Request,
    child: &Request,
    original: &str,
) -> Result<Option<McpProviderBinding>> {
    let mut query = db.prepare_cached(
        "SELECT child,goal,correlation FROM native_worker_delegations WHERE (core,parent)=(?1,?2)",
    )?;
    let mut rows = query.query(params![parent.core, serde_json::to_string(parent)?])?;
    let mut binding = None;
    while let Some(row) = rows.next()? {
        let children: Children = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let raw: String;
        let (children, goals) = match children {
            Children::Single(id) if &id == child => {
                raw = row.get(1)?;
                (vec![id], Goals::Single(raw))
            }
            Children::Parallel(ids) if ids.contains(child) => {
                raw = row.get(1)?;
                let goals = Goals::Parallel(serde_json::from_str(&raw)?);
                (ids, goals)
            }
            _ => continue,
        };
        ensure!(
            goals.valid() && children.len() == goals.items().len(),
            "Invalid durable delegation"
        );
        for (id, goal) in children.iter().zip(goals.items()) {
            if id == child {
                ensure!(
                    goal == original && binding.is_none(),
                    "Unverified Worker child goal"
                );
                let correlation: McpCorrelation = serde_json::from_str(&row.get::<_, String>(2)?)?;
                binding = Some(correlation.binding);
            }
        }
    }
    Ok(binding)
}

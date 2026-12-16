use crate::{
    Request,
    agent_tool::{McpCorrelation, McpProviderBinding},
    kernel::{Actor, Kernel, Phase, Turn},
    mcp::WorkerReceipt,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) const ALIAS: &str = "delegate";
/// DL.AgentNativeDelegate.maxGoals / DL.AgentWorkerLifecycle.maxFanOut.
pub(crate) const MAX_GOALS: usize = 8;
/// DL.AgentWorkerLifecycle.maxLiveWorkers.
pub(crate) const MAX_LIVE_WORKERS: usize = 8;
const LEGACY_PARALLEL_ALIAS: &str = "delegate_parallel";
const MAX_TITLE: usize = 96;
const MAX_TITLE_CHARS: usize = 32;
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS native_worker_delegations(
 core INTEGER NOT NULL, parent TEXT NOT NULL, source_epoch INTEGER NOT NULL, worker INTEGER NOT NULL,
 child TEXT NOT NULL, goal TEXT NOT NULL, correlation TEXT NOT NULL,
 PRIMARY KEY(core,parent,source_epoch), UNIQUE(core,parent,worker,correlation)) WITHOUT ROWID;
 CREATE TABLE IF NOT EXISTS worker_task_titles(
  core INTEGER NOT NULL, request TEXT NOT NULL, title TEXT NOT NULL,
  PRIMARY KEY(core,request)) WITHOUT ROWID;";

#[derive(Debug)]
pub(crate) struct Selection {
    pub goals: Vec<String>,
    pub titles: Vec<Option<String>>,
    pub correlation: McpCorrelation,
}

fn valid_title(title: &str) -> bool {
    (1..=MAX_TITLE).contains(&title.len())
        && title.chars().count() <= MAX_TITLE_CHARS
        && title
            .chars()
            .all(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
        && !title.trim_matches(' ').is_empty()
}

pub(crate) fn schema() -> Value {
    let text = json!({"type":"string","minLength":1,"description":"Full task instructions."});
    let title = json!({"type":"string","maxLength":MAX_TITLE_CHARS,"description":"Optional one-line display title in the user's language, at most 96 UTF-8 bytes."});
    let brief = json!({"type":"object","required":["goal"],"additionalProperties":true,"properties":{"goal":text,"title":title}});
    let item = json!({"anyOf":[text,brief]});
    json!({"type":"object","required":["goal"],"additionalProperties":true,"properties":{
        "goal":crate::agent_tool::array_first(Some(MAX_GOALS), item, [brief,text]),
        "title":{ "type":"string", "maxLength":MAX_TITLE_CHARS,
                   "description":"Optional display title for a single goal. For multiple goals, title each item separately if needed." }
    }})
}

pub(crate) fn valid_goals(goals: &[String]) -> bool {
    !goals.is_empty() && goals.iter().all(|goal| !goal.is_empty())
}

/// DL.AgentNativeDelegate.admittedGoals / maxGoals.
pub(crate) fn admitted_goals(goals: &[String]) -> bool {
    valid_goals(goals) && goals.len() <= MAX_GOALS
}

pub(crate) fn parse(args: &Value) -> Result<(Vec<String>, Vec<Option<String>>)> {
    // The wire decoder already rejects duplicate keys. Project only goals
    // and display titles; unknown fields never reach the dispatch plan.
    let fields = args
        .as_object()
        .context("Tool arguments must be an object")?;
    let items = crate::agent_tool::goal_items(fields)?;
    ensure!(!items.is_empty(), "Expected at least one goal");
    ensure!(
        items.len() <= MAX_GOALS,
        "At most {MAX_GOALS} goals can be delegated at once"
    );
    let read_title = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .filter(|title| valid_title(title))
            .map(str::to_owned)
    };
    let mut goals = Vec::with_capacity(items.len());
    let mut titles = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let (goal, title) = if item.is_string() {
            (item.as_str(), None)
        } else {
            let brief = item.as_object().with_context(|| {
                format!(
                    "Goal {} must be text or an object with goal and optional title",
                    index + 1
                )
            })?;
            ensure!(
                !brief.contains_key("goals"),
                "Goal {} must use goal, not goals",
                index + 1
            );
            (
                brief.get("goal").and_then(Value::as_str),
                read_title(brief.get("title")),
            )
        };
        let goal = goal
            .filter(|s| !s.is_empty())
            .with_context(|| format!("Goal {} needs nonempty text", index + 1))?;
        goals.push(goal.to_owned());
        titles.push(title.or_else(|| {
            (items.len() == 1)
                .then(|| read_title(fields.get("title")))
                .flatten()
        }));
    }
    ensure!(admitted_goals(&goals), "Invalid worker delegation goals");
    Ok((goals, titles))
}

pub(crate) fn title(db: &Connection, r: &Request) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT title FROM worker_task_titles WHERE (core,request)=(?1,?2)",
            params![r.core, serde_json::to_string(r)?],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn bind_titles(
    db: &Connection,
    children: &[Request],
    titles: &[Option<String>],
) -> Result<()> {
    ensure!(
        children.len() == titles.len(),
        "Invalid worker task title count"
    );
    for (child, title) in children.iter().zip(titles) {
        let Some(title) = title.as_deref().filter(|s| valid_title(s)) else {
            continue;
        };
        db.execute(
            "INSERT INTO worker_task_titles VALUES (?1,?2,?3)",
            params![child.core, serde_json::to_string(child)?, title],
        )?;
    }
    Ok(())
}

pub(crate) fn batch_args(
    goals: &[String],
    titles: Option<&[Option<String>]>,
    legacy: bool,
) -> Result<Value> {
    ensure!(
        titles.is_none_or(|titles| titles.len() == goals.len()),
        "Invalid worker task title count"
    );
    let items = goals
        .iter()
        .enumerate()
        .map(
            |(index, goal)| match titles.and_then(|titles| titles[index].as_deref()) {
                Some(title) => json!({"goal":goal,"title":title}),
                None => json!(goal),
            },
        )
        .collect::<Vec<_>>();
    Ok(json!({(if legacy { "goals" } else { "goal" }):items}))
}

// Legacy rows have a request object or a request array with an old-style goal array.
// New rows store an ordered child array and a tagged, canonical goal list.
#[derive(Deserialize)]
#[serde(untagged)]
enum Children {
    Single(Request),
    Parallel(Vec<Request>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GoalList {
    Unified { goal: Vec<String> },
    Legacy(Vec<String>),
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
    let duplicate: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM native_worker_delegations WHERE (core,parent)=(?1,?2)
        AND (source_epoch=?3 OR (worker=?4 AND correlation=?5)))",
        params![
            parent.core,
            parent_key,
            source.epoch,
            source.actor,
            correlation
        ],
        |r| r.get(0),
    )?;
    Ok(!duplicate)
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
    ensure!(
        selection.goals.len() == children.len(),
        "Delegation child count does not match the goals"
    );
    db.execute(
        "INSERT INTO native_worker_delegations VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            parent.core,
            serde_json::to_string(parent)?,
            source.epoch,
            source.actor,
            serde_json::to_string(&children)?,
            serde_json::to_string(&json!({"goal":selection.goals}))?,
            serde_json::to_string(&selection.correlation)?
        ],
    )?;
    bind_titles(db, children, &selection.titles)?;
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
            Children::Single(child) => {
                let arguments = match title(db, &child)? {
                    Some(title) => json!({"goal":goal,"title":title}),
                    None => json!({"goal":goal}),
                };
                (vec![child], ALIAS, arguments, false)
            }
            Children::Parallel(ids) => {
                let (goals, legacy) = match serde_json::from_str(&goal)? {
                    GoalList::Unified { goal } => (goal, false),
                    GoalList::Legacy(goals) => (goals, true),
                };
                ensure!(
                    goals.len() == ids.len()
                        && valid_goals(&goals)
                        && (!legacy || goals.len() >= 2),
                    "Invalid durable delegation batch"
                );
                let titles = ids
                    .iter()
                    .map(|child| title(db, child))
                    .collect::<Result<Vec<_>>>()?;
                (
                    ids,
                    if legacy { LEGACY_PARALLEL_ALIAS } else { ALIAS },
                    batch_args(&goals, Some(&titles), legacy)?,
                    true,
                )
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
        let (children, goals) = match children {
            Children::Single(id) if &id == child => (vec![id], vec![row.get(1)?]),
            Children::Parallel(ids) if ids.contains(child) => {
                let raw: String = row.get(1)?;
                let goals = match serde_json::from_str(&raw)? {
                    GoalList::Unified { goal } => goal,
                    GoalList::Legacy(goals) if goals.len() >= 2 => goals,
                    GoalList::Legacy(_) => anyhow::bail!("Invalid legacy delegation batch"),
                };
                (ids, goals)
            }
            _ => continue,
        };
        ensure!(
            valid_goals(&goals) && children.len() == goals.len(),
            "Invalid durable delegation"
        );
        for (id, goal) in children.iter().zip(&goals) {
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

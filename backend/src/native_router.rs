//! The conversation Router's native coordination call; never a device permit.
use crate::{
    Request,
    agent_routing::{CorePlan, LIMIT},
    agent_tool::{McpCorrelation, McpProviderBinding},
    kernel::{Kernel, Phase},
    mcp::WorkerReceipt,
};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(crate) const ALIAS: &str = "dl_route_workers";
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS agent_core_native_children(
 core INTEGER NOT NULL, request_key INTEGER NOT NULL, epoch INTEGER NOT NULL, children TEXT NOT NULL,
 PRIMARY KEY(core,request_key,epoch), FOREIGN KEY(core,epoch) REFERENCES agent_core_plans(core,epoch)) WITHOUT ROWID;";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Decision {
    pub goals: Vec<String>,
    pub correlation: McpCorrelation,
}

pub(crate) fn valid_goals(goals: &[String]) -> bool {
    (1..=LIMIT as usize).contains(&goals.len())
        && goals.iter().all(|goal| (1..=16_384).contains(&goal.len()))
}

pub(crate) fn schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["goals"],"properties":{
        "goals":{"type":"array","minItems":1,"maxItems":LIMIT,
                  "items":{"type":"string","minLength":1,"maxLength":16384}}}})
}

pub(crate) fn parse(args: Value) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        goals: Vec<String>,
    }
    let Args { goals } = serde_json::from_value(args)?;
    ensure!(
        valid_goals(&goals),
        "Expected one to 32 bounded Router goals"
    );
    Ok(goals)
}

/// Called in the same transaction as the Actor facts and plan settlement.
pub(crate) fn link(db: &Connection, r: &Request, epoch: u64, children: &[Request]) -> Result<()> {
    db.execute(
        "INSERT INTO agent_core_native_children VALUES (?1,?2,?3,?4)",
        params![
            r.core as i64,
            r.key,
            epoch,
            serde_json::to_string(children)?
        ],
    )?;
    Ok(())
}

pub(crate) fn child_binding(
    db: &Connection,
    parent: &Request,
    child: &Request,
    original: &str,
) -> Result<Option<McpProviderBinding>> {
    let mut query = db.prepare_cached(
        "SELECT k.children,p.body,p.settled FROM agent_core_native_children k
         LEFT JOIN agent_core_plans p ON (p.core,p.request_key,p.epoch)=(k.core,k.request_key,k.epoch)
         WHERE (k.core,k.request_key)=(?1,?2)",
    )?;
    let mut rows = query.query(params![parent.core as i64, parent.key])?;
    let mut binding = None;
    while let Some(row) = rows.next()? {
        let children: Vec<Request> = serde_json::from_str(&row.get::<_, String>(0)?)?;
        if !children.contains(child) {
            continue;
        }
        ensure!(row.get::<_, bool>(2)?, "Router dispatch is not settled");
        let CorePlan::NativeFanOut(decision) = serde_json::from_str(&row.get::<_, String>(1)?)?
        else {
            anyhow::bail!("Router child link is not a native plan");
        };
        ensure!(
            valid_goals(&decision.goals) && children.len() == decision.goals.len(),
            "Invalid Router child link"
        );
        for (id, goal) in children.iter().zip(&decision.goals) {
            if id == child {
                ensure!(
                    goal == original && binding.is_none(),
                    "Unverified Router child goal"
                );
                binding = Some(decision.correlation.binding.clone());
            }
        }
    }
    Ok(binding)
}

pub(crate) fn receipt(
    db: &Connection,
    kernel: &Kernel,
    r: &Request,
) -> Result<Option<(BTreeSet<Request>, WorkerReceipt)>> {
    let row = db
        .query_row(
            "SELECT k.children,p.body FROM agent_core_native_children k
        JOIN agent_core_plans p ON (p.core,p.epoch,p.request_key)=(k.core,k.epoch,k.request_key)
        WHERE (k.core,k.request_key)=(?1,?2) AND p.settled=1 ORDER BY k.epoch DESC LIMIT 1",
            params![r.core as i64, r.key],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let Some((children, plan)) = row else {
        return Ok(None);
    };
    let CorePlan::NativeFanOut(decision) = serde_json::from_str(&plan)? else {
        anyhow::bail!("Router child link is not a native plan");
    };
    let children: Vec<Request> = serde_json::from_str(&children)?;
    ensure!(
        valid_goals(&decision.goals) && children.len() == decision.goals.len(),
        "Invalid Router child link"
    );
    let mut joined = Vec::with_capacity(children.len());
    let mut error = false;
    for child in &children {
        ensure!(
            child.parent().as_ref() == Some(r),
            "Router child outside its request"
        );
        let phase = &kernel
            .jobs
            .get(child)
            .context("Missing Router child task")?
            .phase;
        if phase.live() {
            return Ok(None);
        }
        error |= matches!(
            phase,
            Phase::Cancelled | Phase::Finished(crate::Outcome::Failure(_))
        );
        joined.push(json!({"request":child,"phase":phase}));
    }
    // No older native-linked child result may bypass the route guard by
    // falling back to the regular conversation payload.
    let mut all_linked = children.into_iter().collect::<BTreeSet<_>>();
    let mut query = db.prepare_cached(
        "SELECT children FROM agent_core_native_children WHERE (core,request_key)=(?1,?2)",
    )?;
    for row in query.query_map(params![r.core as i64, r.key], |row| row.get::<_, String>(0))? {
        all_linked.extend(serde_json::from_str::<Vec<Request>>(&row?)?);
    }
    Ok(Some((
        all_linked,
        WorkerReceipt {
            correlation: decision.correlation,
            alias: ALIAS.into(),
            arguments: json!({"goals":decision.goals}),
            result: json!({"children":joined}),
            error,
        },
    )))
}

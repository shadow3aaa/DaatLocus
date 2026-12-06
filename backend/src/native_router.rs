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

pub(crate) const ALIAS: &str = "route_workers";
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS agent_core_native_children(
 core INTEGER NOT NULL, request_key INTEGER NOT NULL, epoch INTEGER NOT NULL, children TEXT NOT NULL,
 PRIMARY KEY(core,request_key,epoch), FOREIGN KEY(core,epoch) REFERENCES agent_core_plans(core,epoch)) WITHOUT ROWID;";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Decision {
    pub goals: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub titles: Option<Vec<Option<String>>>,
    #[serde(default)]
    pub unified: bool,
    pub correlation: McpCorrelation,
}

pub(crate) fn valid_goals(goals: &[String]) -> bool {
    crate::native_delegate::valid_goals(goals, LIMIT as usize)
}

pub(crate) fn schema() -> Value {
    crate::native_delegate::schema(LIMIT as usize)
}

pub(crate) fn parse(args: Value) -> Result<(Vec<String>, Vec<Option<String>>)> {
    crate::native_delegate::parse(&args, LIMIT as usize)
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
    let children: Vec<Request> = serde_json::from_str(&children)?;
    let Some(receipt) = settled_receipt(kernel, r, &children, &plan)? else {
        return Ok(None);
    };
    // No older native-linked child result may bypass the route guard by
    // falling back to the regular conversation payload.
    let mut all_linked = children.into_iter().collect::<BTreeSet<_>>();
    let mut query = db.prepare_cached(
        "SELECT children FROM agent_core_native_children WHERE (core,request_key)=(?1,?2)",
    )?;
    for row in query.query_map(params![r.core as i64, r.key], |row| row.get::<_, String>(0))? {
        all_linked.extend(serde_json::from_str::<Vec<Request>>(&row?)?);
    }
    Ok(Some((all_linked, receipt)))
}

pub(crate) fn trace_receipts(
    db: &Connection,
    kernel: &Kernel,
    r: &Request,
    limit: usize,
) -> Result<Vec<WorkerReceipt>> {
    let mut query = db.prepare_cached(
        "SELECT k.children,p.body FROM agent_core_native_children k
        JOIN agent_core_plans p ON (p.core,p.epoch,p.request_key)=(k.core,k.epoch,k.request_key)
        WHERE (k.core,k.request_key)=(?1,?2) AND p.settled=1 ORDER BY k.epoch LIMIT ?3",
    )?;
    let mut rows = query.query(params![r.core, r.key, limit])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let children = serde_json::from_str::<Vec<Request>>(&row.get::<_, String>(0)?)?;
        if let Some(receipt) = settled_receipt(kernel, r, &children, &row.get::<_, String>(1)?)? {
            out.push(receipt);
        }
    }
    Ok(out)
}

fn settled_receipt(
    kernel: &Kernel,
    r: &Request,
    children: &[Request],
    plan: &str,
) -> Result<Option<WorkerReceipt>> {
    let CorePlan::NativeFanOut(decision) = serde_json::from_str(plan)? else {
        anyhow::bail!("Router child link is not a native plan");
    };
    ensure!(
        valid_goals(&decision.goals) && children.len() == decision.goals.len(),
        "Invalid Router child link"
    );
    let mut joined = Vec::with_capacity(children.len());
    let mut error = false;
    for child in children {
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
    Ok(Some(WorkerReceipt {
        correlation: decision.correlation,
        alias: ALIAS.into(),
        arguments: crate::native_delegate::batch_args(
            &decision.goals,
            decision.titles.as_deref(),
            !decision.unified,
        )?,
        result: json!({"children":joined}),
        error,
    }))
}

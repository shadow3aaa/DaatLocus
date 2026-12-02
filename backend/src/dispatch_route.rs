//! Provenance of a goal crossing the Provider inference boundary.
use crate::{
    Actor, Request, agent_routing::CorePlan, agent_tool::McpProviderBinding, kernel::Event,
};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};

pub(crate) const LEGACY_TABLE: &str = "agent_core_legacy_children";
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS agent_core_legacy_children(
    core INTEGER NOT NULL, request_key INTEGER NOT NULL, child_key INTEGER NOT NULL,
    epoch INTEGER NOT NULL, ordinal INTEGER NOT NULL, worker INTEGER NOT NULL,
    PRIMARY KEY(core,request_key,child_key), UNIQUE(core,epoch,ordinal),
    FOREIGN KEY(core,epoch) REFERENCES agent_core_plans(core,epoch)) WITHOUT ROWID;";
pub(crate) const INVALID_LEGACY: &str =
    "The stored legacy Router fan-out has invalid goals. No Workers were dispatched.";

pub(crate) struct LegacyChild {
    key: u64,
    worker: Actor,
}

/// Project the ordered guarded Actor batch, not earlier tasks with similar text.
pub(crate) fn legacy_children(
    parent: &Request,
    goals: &[String],
    events: &[Event],
) -> Result<Vec<LegacyChild>> {
    ensure!(
        parent.children.is_empty(),
        "Legacy fan-out requires a Router root"
    );
    let mut children = Vec::with_capacity(goals.len());
    for event in events {
        if let Event::Delegate(source, child, worker, body, _) = event {
            ensure!(
                source == parent
                    && child.parent().as_ref() == Some(parent)
                    && goals.get(children.len()) == Some(&body.text),
                "Invalid legacy fan-out assignment"
            );
            children.push(LegacyChild {
                key: child.children[0],
                worker: *worker,
            });
        }
    }
    ensure!(
        children.len() == goals.len(),
        "Incomplete legacy fan-out assignments"
    );
    Ok(children)
}

/// Called in the same writer transaction as the guarded facts and settlement.
pub(crate) fn record_legacy(
    db: &Connection,
    parent: &Request,
    epoch: u64,
    children: &[LegacyChild],
) -> Result<()> {
    let mut insert = db.prepare_cached(
        "INSERT INTO agent_core_legacy_children
        (core,request_key,child_key,epoch,ordinal,worker) VALUES (?1,?2,?3,?4,?5,?6)",
    )?;
    for (ordinal, child) in children.iter().enumerate() {
        insert.execute(params![
            parent.core as i64,
            parent.key,
            child.key,
            epoch,
            ordinal,
            child.worker as i64
        ])?;
    }
    Ok(())
}

fn legacy_provenance(db: &Connection, r: &Request, worker: Actor, original: &str) -> Result<bool> {
    let [key] = r.children.as_slice() else {
        return Ok(false);
    };
    let row = db.query_row("SELECT c.worker,c.ordinal,p.settled,p.body FROM agent_core_legacy_children c
        LEFT JOIN agent_core_plans p ON (p.core,p.request_key,p.epoch)=(c.core,c.request_key,c.epoch)
        WHERE (c.core,c.request_key,c.child_key)=(?1,?2,?3)",
        params![r.core as i64,r.key,key],
        |row| Ok((row.get::<_,i64>(0)?,row.get::<_,usize>(1)?,row.get::<_,bool>(2)?,row.get::<_,String>(3)?)),
    ).optional()?;
    let Some((assigned, ordinal, settled, plan)) = row else {
        return Ok(false);
    };
    let CorePlan::FanOut(goals) = serde_json::from_str(&plan)? else {
        anyhow::bail!("Legacy fan-out link is not a non-native plan");
    };
    ensure!(
        settled
            && assigned == worker as i64
            && crate::native_router::valid_goals(&goals)
            && goals.get(ordinal).map(String::as_str) == Some(original),
        "Unverified legacy fan-out assignment"
    );
    Ok(true)
}

pub(crate) enum Origin {
    Ordinary,
    Unknown,
    Native(McpProviderBinding),
}

impl Origin {
    pub(crate) fn permits(&self, current: &McpProviderBinding) -> bool {
        match self {
            Self::Ordinary => true,
            Self::Unknown => false,
            Self::Native(old) => old.permits_history(current),
        }
    }
}

pub(crate) fn task(db: &Connection, r: &Request, worker: Actor, original: &str) -> Origin {
    fn resolve(db: &Connection, r: &Request, worker: Actor, original: &str) -> Result<Origin> {
        let Some(parent) = r.parent() else {
            return Ok(Origin::Ordinary);
        };
        let native = if parent.children.is_empty() {
            crate::native_router::child_binding(db, &parent, r, original)?
        } else {
            crate::native_delegate::child_binding(db, &parent, r, original)?
        };
        let legacy = legacy_provenance(db, r, worker, original)?;
        let outbox = crate::agent_routing::local_dispatch_provenance(db, r, worker, original)?;
        let ordinary = legacy || outbox;
        Ok(match (native, ordinary) {
            (Some(binding), false) => Origin::Native(binding),
            (None, true) => Origin::Ordinary,
            _ => Origin::Unknown,
        })
    }
    resolve(db, r, worker, original).unwrap_or(Origin::Unknown)
}

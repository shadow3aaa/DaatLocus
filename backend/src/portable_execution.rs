//! Offline transport of a sealed execution ledger between private installations.
use crate::{Backend, ExecutionController, ExecutionLease, deployment, store::Store};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};
use tempfile::NamedTempFile;

const DATABASE: &str = "dl.sqlite";
const SLOT: &str = "portable-slot.json";
const IMAGE_VERSION: u32 = 1;

// Copy rows into a fresh schema, never an arbitrary source page, DDL, sidecar
// or freelist. Keep execution history even if old credentials will not work.
const EXECUTION_TABLES: &[&str] = &[
    "facts",
    "feed",
    "notes",
    "native_note_calls",
    "native_worker_delegations",
    "worker_task_titles",
    "terminal_receipts",
    "native_terminal_calls",
    "retired_workers",
    "attachments",
    "owner_refs",
    "inherited_turns",
    "snapshot_v1",
    "snapshot_v2",
    "threads",
    "native_channel_calls",
    "thread_messages",
    "native_thread_reads",
    "thread_subscriptions",
    "thread_inbox",
    "thread_worker_claims",
    "thread_worker_receipts",
    "worker_permission_reviews",
    "native_permission_calls",
    "worker_permission_auto_policy",
    "worker_permission_auto_attempts",
    "worker_permission_grants",
    "mcp_stdio_epoch",
    "mcp_stdio_calls",
    "mcp_stdio_worker_bindings",
    "mcp_stdio_worker_aliases",
    "agent_trace",
    "bash_tool_stages",
    "native_timer_calls",
    "agent_routers",
    "agent_triggers",
    "agent_assessment_rules",
    "agent_assessment_claims",
    "agent_assessment_receipts",
    "agent_router_queue",
    "agent_timer_schedules",
    "telegram_groups",
    "calendar_bindings",
    "calendar_observations",
    "agent_batches",
    "agent_actions",
    "agent_notice_receipts",
    "agent_local_results",
    "agent_core_captures",
    "agent_idle_captures",
    "agent_idle_tasks",
    "agent_teams",
    "agent_team_members",
    "agent_team_device_slots",
    "agent_core_plans",
    crate::dispatch_route::LEGACY_TABLE,
    "agent_core_native_children",
    "agent_core_native_reads",
    "github_instances",
    "github_ingress_bindings",
    "github_poll_cursors",
    "github_event_tasks",
    "github_worker_reads",
    "github_login_receipts",
    "github_comment_grants",
    "device_tasks",
    "device_worker_runs",
    "watchdog_alerts",
    "watchdog_recoveries",
];

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub(crate) controller: ExecutionController,
    pub(crate) verifier: [u8; 32],
    version: u32,
}

impl Offer {
    pub(crate) fn validate(&self) -> Result<()> {
        let (_, id) = deployment::fields(self.controller);
        ensure!(
            self.version == IMAGE_VERSION && (1..=i64::MAX as u64).contains(&id),
            "Invalid destination offer"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Slot {
    controller: ExecutionController,
    secret: [u8; 32],
}

impl Slot {
    fn offer(&self) -> Offer {
        Offer {
            controller: self.controller,
            verifier: deployment::verifier(&self.secret),
            version: IMAGE_VERSION,
        }
    }
}

pub fn prepare(dir: &Path, controller: ExecutionController) -> Result<Offer> {
    let slot = Slot {
        controller,
        secret: deployment::random()?,
    };
    let offer = slot.offer();
    offer.validate()?;
    fs::create_dir_all(dir)?;
    ensure!(
        !dir.join(DATABASE).try_exists()?,
        "Destination already has an execution store"
    );
    write_private(&dir.join(SLOT), &slot)?;
    Ok(offer)
}

pub fn prepared_offer(dir: &Path) -> Result<Offer> {
    let slot: Slot = read_private(&dir.join(SLOT))?;
    Ok(slot.offer())
}

/// Local writer path. A running authority service may use `SealPortable`
/// instead; shut it down to release the SQLite handle before exporting.
pub fn seal(dir: &Path, lease: Option<&ExecutionLease>, offer: &Offer) -> Result<()> {
    ensure!(
        dir.join(DATABASE).is_file(),
        "Source execution store does not exist"
    );
    let backend = match lease {
        Some(lease) => Backend::open_execution(dir, lease)?,
        None => Backend::open(dir)?,
    };
    backend
        .seal_execution_for_transfer(offer)
        .map_err(|error| error.into_parts().1)
}

pub fn export(dir: &Path, output: &Path) -> Result<()> {
    project(&dir.join(DATABASE), output, None)
}

/// Install into the locally prepared slot, never replacing an existing store.
/// Transfer the image privately and authenticate its source before installing.
pub fn install(dir: &Path, image: &Path) -> Result<()> {
    let slot: Slot = read_private(&dir.join(SLOT))?;
    project(image, &dir.join(DATABASE), Some(&slot))
}

pub fn installed_lease(dir: &Path) -> Result<ExecutionLease> {
    let slot: Slot = read_private(&dir.join(SLOT))?;
    let db = Connection::open_with_flags(dir.join(DATABASE), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    ensure!(!deployment::sealed(&db)?, "Execution store is sealed");
    deployment::portable_lease(&db, slot.secret)
}

pub fn read_private<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let mut body = Vec::new();
    File::open(path)?.take(4097).read_to_end(&mut body)?;
    ensure!(body.len() <= 4096, "Transfer metadata exceeds size limit");
    serde_json::from_slice(&body).map_err(|_| anyhow::anyhow!("Invalid transfer metadata"))
}

pub fn write_private(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(parent(path))?;
    tmp.write_all(&serde_json::to_vec(value)?)?;
    publish(tmp, path)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn publish(tmp: NamedTempFile, output: &Path) -> Result<()> {
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(output).map_err(|e| e.error)?;
    #[cfg(unix)]
    File::open(parent(output))?.sync_all()?;
    Ok(())
}

fn project(input: &Path, output: &Path, slot: Option<&Slot>) -> Result<()> {
    ensure!(!output.try_exists()?, "Transfer output already exists");
    // Keep host files separate. The attached file is opened read-only; its
    // schema never runs as the destination schema.
    let mut uri = url::Url::from_file_path(input.canonicalize()?)
        .map_err(|_| anyhow::anyhow!("Cannot address transfer input"))?;
    uri.set_query(Some("mode=ro"));
    let temp = NamedTempFile::new_in(parent(output))?;
    Store::create_transfer_schema(temp.path())?;
    let mut db = Connection::open(temp.path())?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA synchronous=FULL; PRAGMA foreign_keys=OFF;",
    )?;
    db.execute("ATTACH DATABASE ?1 AS origin", [uri.as_str()])?;
    let tx = db.transaction()?;
    let (mode, raw): (u8, String) = tx
        .query_row(
            "SELECT mode,offer FROM origin.portable_execution_seal WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .context("Transfer input is not sealed")?;
    let offer: Offer = serde_json::from_str(&raw)?;
    offer.validate()?;
    let (workspace, epoch): ([u8; 32], u64) = tx.query_row(
        "SELECT workspace,epoch FROM origin.execution_authority WHERE id=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (kind, owner) = deployment::fields(offer.controller);
    let next = match slot {
        None => {
            ensure!(mode == 1, "Only a sealed source can be exported");
            epoch
                .checked_add(1)
                .filter(|n| *n <= i64::MAX as u64)
                .context("Transfer epoch exhausted")?
        }
        Some(slot) => {
            ensure!(
                mode == 2 && offer == slot.offer(),
                "Image does not match the private destination slot"
            );
            let agrees: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM origin.execution_authority
                WHERE id=1 AND kind=?1 AND owner=?2 AND verifier=?3 AND epoch>0)",
                params![kind, owner, offer.verifier.as_slice()],
                |r| r.get(0),
            )?;
            ensure!(agrees, "Image has no matching successor lease");
            epoch
        }
    };
    tx.execute_batch(
        "DELETE FROM main.feed; DELETE FROM main.facts; DELETE FROM main.execution_authority;",
    )?;
    for &table in EXECUTION_TABLES {
        // Older images have no evidence for these additive ledgers. A fresh
        // destination leaves them empty; it does not reconstruct grants or calls.
        if matches!(
            table,
            crate::dispatch_route::LEGACY_TABLE
                | "github_poll_cursors"
                | "github_worker_reads"
                | "github_login_receipts"
                | "github_event_tasks"
                | "worker_task_titles"
                | "native_channel_calls"
        ) && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM origin.sqlite_schema WHERE type='table' AND name=?1)",
            [table],
            |row| row.get::<_, bool>(0),
        )? {
            continue;
        }
        // Use the local columns in schema order. New incompatible schemas
        // fail rather than silently dropping a required execution table.
        let mut cols = tx.prepare("SELECT name FROM pragma_table_info(?1,'main') ORDER BY cid")?;
        let cols = cols
            .query_map([table], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ensure!(
            !cols.is_empty(),
            "Missing destination execution table {table}"
        );
        let columns = cols
            .iter()
            .map(|name| format!("\"{}\"", name.replace('"', "\"\"")))
            .collect::<Vec<_>>();
        let legacy_timer = table == "agent_timer_schedules" && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('agent_timer_schedules','origin') WHERE name='manual_pause')",
            [], |row| row.get::<_, bool>(0),
        )?;
        let legacy_review = table == "worker_permission_auto_policy" && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('worker_permission_auto_policy','origin') WHERE name='enabled')",
            [], |row| row.get::<_, bool>(0),
        )?;
        let select = columns
            .iter()
            .map(|name| {
                if legacy_timer && name == "\"manual_pause\"" {
                    "0".into()
                } else if legacy_review && name == "\"enabled\"" {
                    "1".into()
                } else {
                    format!("src.{name}")
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        tx.execute(
            &format!(
                "INSERT INTO main.\"{table}\"({}) SELECT {select} FROM origin.\"{table}\" AS src",
                columns.join(",")
            ),
            [],
        )?;
        tx.execute("DELETE FROM main.sqlite_sequence WHERE name=?1", [table])?;
        tx.execute("INSERT INTO main.sqlite_sequence SELECT name,seq FROM origin.sqlite_sequence WHERE name=?1", [table])?;
    }
    tx.execute_batch(crate::agent_routing::RETIRE_REMOVED_NOTICES)?;
    tx.execute(
        "INSERT INTO main.execution_authority VALUES(1,?1,?2,?3,?4,?5)",
        params![
            workspace.as_slice(),
            next,
            kind,
            owner,
            offer.verifier.as_slice()
        ],
    )?;
    if slot.is_none() {
        tx.execute(
            "INSERT INTO main.portable_execution_seal VALUES(1,2,?1)",
            [raw],
        )?;
    }
    tx.commit()?;
    db.close().map_err(|(_, err)| err)?;
    publish(temp, output)
}

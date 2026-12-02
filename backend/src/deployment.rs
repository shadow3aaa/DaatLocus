//! WorkspaceHandoff: one durable authority on the SQLite writer boundary.
use anyhow::{Result, ensure};
use ring::hmac;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

const MAX_ID: u64 = i64::MAX as u64;
pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS execution_authority(
 id INTEGER PRIMARY KEY CHECK(id=1), workspace BLOB NOT NULL CHECK(length(workspace)=32),
 epoch INTEGER NOT NULL, kind INTEGER NOT NULL, owner INTEGER NOT NULL, verifier BLOB);
CREATE TABLE IF NOT EXISTS portable_execution_seal(
 id INTEGER PRIMARY KEY CHECK(id=1), mode INTEGER NOT NULL CHECK(mode IN (1,2)), offer TEXT NOT NULL);";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionController {
    Local(u64),
    Cloud(u64),
}

/// A bearer capability for this authority, not a checkpoint or a Provider
/// credential. Give it only to the intended controller over a trusted channel.
/// It can be prepared and retained by the target before the source commits.
#[derive(Serialize, Deserialize)]
pub struct ExecutionLease {
    workspace: [u8; 32],
    epoch: u64,
    controller: ExecutionController,
    secret: [u8; 32],
}

impl ExecutionLease {
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn controller(&self) -> ExecutionController {
        self.controller
    }

    fn verifier(&self) -> [u8; 32] {
        verifier(&self.secret)
    }
}

pub(crate) fn verifier(secret: &[u8; 32]) -> [u8; 32] {
    // A 256-bit bearer is verified with a fixed domain separator. Neither
    // the authority row nor a runtime snapshot contains the bearer itself.
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let tag = hmac::sign(&key, b"Daat Locus execution authority v1");
    let mut verifier = [0; 32];
    verifier.copy_from_slice(tag.as_ref());
    verifier
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Authority {
    workspace: [u8; 32],
    epoch: u64,
    controller: ExecutionController,
    verifier: Option<[u8; 32]>,
}

#[derive(Clone, Copy)]
pub(crate) enum Open<'a> {
    Unmanaged,
    Leased(&'a ExecutionLease),
    Service,
}

pub(crate) fn random() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Execution authority randomness unavailable"))?;
    Ok(bytes)
}

pub(crate) fn fields(controller: ExecutionController) -> (u8, u64) {
    match controller {
        ExecutionController::Local(id) => (0, id),
        ExecutionController::Cloud(id) => (1, id),
    }
}

fn load(db: &Connection) -> Result<Option<Authority>> {
    let row = db
        .query_row(
            "SELECT workspace,epoch,kind,owner,verifier FROM execution_authority WHERE id=1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, u64>(1)?,
                    r.get::<_, u8>(2)?,
                    r.get::<_, u64>(3)?,
                    r.get(4)?,
                ))
            },
        )
        .optional()?;
    row.map(|(workspace, epoch, kind, owner, verifier)| {
        let controller = match kind {
            0 => ExecutionController::Local(owner),
            1 => ExecutionController::Cloud(owner),
            _ => anyhow::bail!("Invalid durable execution controller"),
        };
        Ok(Authority {
            workspace,
            epoch,
            controller,
            verifier,
        })
    })
    .transpose()
}

impl Authority {
    /// For an internal pulse or ingress whose narrower credential was checked in this transaction.
    pub(crate) fn enter_ingress(&self, db: &Connection) -> Result<bool> {
        let Some(verifier) = &self.verifier else {
            return Ok(false);
        };
        let (kind, owner) = fields(self.controller);
        Ok(db.execute("INSERT INTO temp.dl_request_scope SELECT workspace,epoch,kind,owner,verifier FROM main.execution_authority
            WHERE id=1 AND workspace=?1 AND epoch=?2 AND kind=?3 AND owner=?4 AND verifier=?5
            AND NOT EXISTS(SELECT 1 FROM main.portable_execution_seal)",
            params![self.workspace.as_slice(),self.epoch,kind,owner,verifier.as_slice()])? == 1)
    }
    pub(crate) fn open(db: &Connection, mode: Open<'_>) -> Result<Self> {
        ensure!(!sealed(db)?, "This execution store is sealed for transfer");
        let durable = match load(db)? {
            Some(row) => row,
            None => {
                ensure!(
                    matches!(mode, Open::Unmanaged),
                    "This database has not issued a lease"
                );
                let workspace = random()?;
                db.execute(
                    "INSERT INTO execution_authority VALUES(1,?1,0,0,0,NULL)",
                    [workspace.as_slice()],
                )?;
                Self {
                    workspace,
                    epoch: 0,
                    controller: ExecutionController::Local(0),
                    verifier: None,
                }
            }
        };
        let allowed = match mode {
            Open::Unmanaged => {
                durable.epoch == 0
                    && durable.controller == ExecutionController::Local(0)
                    && durable.verifier.is_none()
            }
            Open::Leased(token) => durable.authenticates(token),
            // Only a trusted local server boot path may use this mode. It
            // cannot be requested over the network and cannot bootstrap a lease.
            Open::Service => durable.epoch != 0 && durable.verifier.is_some(),
        };
        ensure!(allowed, "Current execution lease required");
        Ok(durable)
    }

    pub(crate) fn seal_source(
        &self,
        db: &Connection,
        offer: &crate::portable_execution::Offer,
    ) -> Result<()> {
        offer.validate()?;
        self.next_epoch(offer.controller)?;
        ensure!(
            db.execute(
                "INSERT INTO portable_execution_seal SELECT 1,1,?1 FROM execution_authority
            WHERE id=1 AND workspace=?2 AND epoch=?3 AND verifier IS ?4",
                params![
                    serde_json::to_string(offer)?,
                    self.workspace.as_slice(),
                    self.epoch,
                    self.verifier.as_ref().map(|v| v.as_slice())
                ]
            )? == 1,
            "Execution authority changed before sealing"
        );
        Ok(())
    }

    pub(crate) fn authenticates(&self, token: &ExecutionLease) -> bool {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &token.secret);
        token.workspace == self.workspace
            && token.epoch == self.epoch
            && token.controller == self.controller
            && self.verifier.is_some_and(|tag| {
                hmac::verify(&key, b"Daat Locus execution authority v1", &tag).is_ok()
            })
    }

    pub(crate) fn controller(&self) -> ExecutionController {
        self.controller
    }

    fn next_epoch(&self, controller: ExecutionController) -> Result<u64> {
        let (kind, id) = fields(controller);
        ensure!(
            kind != fields(self.controller).0 && (1..=MAX_ID).contains(&id),
            "Handoff requires the opposite controller kind and an explicit target ID"
        );
        ensure!(self.epoch < MAX_ID, "Execution lease epochs exhausted");
        Ok(self.epoch + 1)
    }

    pub(crate) fn prepare(&self, controller: ExecutionController) -> Result<ExecutionLease> {
        let epoch = self.next_epoch(controller)?;
        Ok(ExecutionLease {
            workspace: self.workspace,
            epoch,
            controller,
            secret: random()?,
        })
    }

    pub(crate) fn stage(&self, db: &Connection, lease: &ExecutionLease) -> Result<Self> {
        ensure!(
            lease.workspace == self.workspace
                && lease.epoch == self.next_epoch(lease.controller)?,
            "Prepared execution lease is stale or scoped to another workspace"
        );
        let (kind, owner) = fields(lease.controller);
        let (old_kind, old_owner) = fields(self.controller);
        let verifier = lease.verifier();
        ensure!(
            db.execute(
                "UPDATE execution_authority SET epoch=?1,kind=?2,owner=?3,verifier=?4
          WHERE id=1 AND workspace=?5 AND epoch=?6 AND kind=?7 AND owner=?8 AND verifier IS ?9",
                params![
                    lease.epoch,
                    kind,
                    owner,
                    verifier.as_slice(),
                    self.workspace.as_slice(),
                    self.epoch,
                    old_kind,
                    old_owner,
                    self.verifier.as_ref().map(|v| v.as_slice())
                ]
            )? == 1,
            "Execution authority changed before handoff"
        );
        Ok(Self {
            workspace: self.workspace,
            epoch: lease.epoch,
            controller: lease.controller,
            verifier: Some(verifier),
        })
    }
}

/// SQLite triggers compare against the authority from *inside* each write
/// transaction, including adapter writes reached through the production pump.
/// There is no remote SQL/DDL endpoint. The executor uses one exclusive handle;
/// its temporary request scope cannot leak into a different connection.
pub(crate) fn install_remote_guard(db: &mut Connection) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch(
        "CREATE TEMP TABLE dl_request_scope(workspace BLOB NOT NULL,epoch INTEGER NOT NULL,
        kind INTEGER NOT NULL,owner INTEGER NOT NULL,verifier BLOB NOT NULL);",
    )?;
    let tables = {
        let mut query = tx.prepare("SELECT name FROM main.sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' ORDER BY name")?;
        query
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (index, table) in tables.into_iter().enumerate() {
        let name = table.replace('"', "\"\"");
        for operation in ["INSERT", "UPDATE", "DELETE"] {
            tx.execute_batch(&format!("CREATE TEMP TRIGGER dl_authority_{index}_{operation} BEFORE {operation} ON main.\"{name}\"
                WHEN EXISTS (SELECT 1 FROM main.portable_execution_seal) OR NOT EXISTS (SELECT 1 FROM main.execution_authority AS a JOIN temp.dl_request_scope AS r
                  ON a.workspace=r.workspace AND a.epoch=r.epoch AND a.kind=r.kind AND a.owner=r.owner AND a.verifier=r.verifier WHERE a.id=1)
                BEGIN SELECT RAISE(ABORT, 'Stale or missing execution authority'); END;"))?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub(crate) fn enter_remote(db: &Connection, lease: &ExecutionLease) -> Result<bool> {
    leave_remote(db)?;
    if sealed(db)? {
        return Ok(false);
    }
    let Some(current) = load(db)?.filter(|a| a.authenticates(lease)) else {
        return Ok(false);
    };
    let (kind, owner) = fields(current.controller);
    let verifier = lease.verifier();
    Ok(db.execute("INSERT INTO temp.dl_request_scope SELECT workspace,epoch,kind,owner,verifier FROM main.execution_authority
        WHERE id=1 AND workspace=?1 AND epoch=?2 AND kind=?3 AND owner=?4 AND verifier=?5",
        params![current.workspace.as_slice(), current.epoch, kind, owner, verifier.as_slice()])? == 1)
}

pub(crate) fn sealed(db: &Connection) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM portable_execution_seal)",
        [],
        |r| r.get(0),
    )?)
}

pub(crate) fn portable_lease(db: &Connection, secret: [u8; 32]) -> Result<ExecutionLease> {
    let a = load(db)?.ok_or_else(|| anyhow::anyhow!("Missing imported execution authority"))?;
    let lease = ExecutionLease {
        workspace: a.workspace,
        epoch: a.epoch,
        controller: a.controller,
        secret,
    };
    ensure!(
        a.authenticates(&lease),
        "Image does not match the private destination slot"
    );
    Ok(lease)
}

pub(crate) fn leave_remote(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM temp.dl_request_scope", [])?;
    Ok(())
}

/// Called only after authenticating the narrower watchdog capability in
/// this same transaction. The token never becomes a control-plane lease.
pub(crate) fn enter_watchdog(db: &Connection, epoch: u64) -> Result<()> {
    ensure!(
        db.execute(
            "INSERT INTO temp.dl_request_scope SELECT workspace,epoch,kind,owner,verifier
        FROM main.execution_authority WHERE id=1 AND epoch=?1",
            [epoch]
        )? == 1,
        "Watchdog authority changed before disposition"
    );
    Ok(())
}

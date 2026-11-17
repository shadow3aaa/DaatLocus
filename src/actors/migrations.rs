//! Persistent format transitions preserve history without reviving retired capabilities.
use rusqlite::{Transaction, params};

pub(super) fn session_ownership(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // Persist the transition on every existing identity, including archived workers.
    // A fresh profile has no rows and does not acquire a preset session.
    tx.execute(
        "UPDATE actors SET record=json_set(record,
        '$.session_id','core', '$.role',CASE WHEN id='core' THEN 'session' ELSE 'worker' END,
        '$.title',NULL) WHERE json_type(record,'$.session_id') IS NULL",
        [],
    )?;
    tx.execute(
        "UPDATE events SET record=json_set(record,
         '$.actor.session_id','core',
         '$.actor.role',CASE WHEN json_extract(record,'$.actor.id')='core' THEN 'session' ELSE 'worker' END)
         WHERE json_extract(record,'$.type')='actor_changed'
           AND json_type(record,'$.actor.session_id') IS NULL",
        [],
    )?;
    tx.execute_batch("CREATE INDEX IF NOT EXISTS actors_session ON actors(json_extract(record,'$.session_id'),id);
        CREATE TABLE IF NOT EXISTS session_creation_keys(key TEXT PRIMARY KEY, actor_id TEXT NOT NULL REFERENCES actors(id) ON DELETE CASCADE, request TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS actor_cleanup_pending(actor TEXT PRIMARY KEY);")?;
    Ok(())
}

pub(super) fn remove_actor_capability_lists(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE actors SET record=json_remove(record,
        '$.config.permissions.app_access','$.config.permissions.delegation_apps',
        '$.config.permissions.tools','$.config.permissions.read_only',
        '$.config.permissions.message_targets','$.config.permissions.allow_children')
        WHERE json_type(record,'$.config.permissions.app_access') IS NOT NULL
           OR json_type(record,'$.config.permissions.delegation_apps') IS NOT NULL
           OR json_type(record,'$.config.permissions.tools') IS NOT NULL
           OR json_type(record,'$.config.permissions.read_only') IS NOT NULL
           OR json_type(record,'$.config.permissions.message_targets') IS NOT NULL
           OR json_type(record,'$.config.permissions.allow_children') IS NOT NULL",
        [],
    )?;
    Ok(())
}

pub(super) fn retire_guest_execution(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<()> {
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM stage_public_meta WHERE key='retired_guest_execution')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(());
    }
    // Keep archived facts. Retire only unfinished inputs admitted through the removed guest path.
    tx.execute(
        "UPDATE messages SET status='\"interrupted\"', record=json_set(record,
            '$.status','interrupted', '$.cancel_requested',json('true'),
            '$.error','Guest access was retired', '$.finished_at_ms',?1, '$.updated_at_ms',?1)
         WHERE json_extract(record,'$.origin_share_id') IS NOT NULL
           AND status IN ('\"queued\"','\"running\"')",
        params![now],
    )?;
    tx.execute(
        "UPDATE approvals SET record=json_set(record,'$.decision','cancelled','$.resolved_at_ms',?1)
         WHERE json_extract(record,'$.decision')='pending'
           AND message_id IN (SELECT id FROM messages
             WHERE json_extract(record,'$.origin_share_id') IS NOT NULL)",
        params![now],
    )?;
    tx.execute(
        "INSERT INTO stage_public_meta VALUES('retired_guest_execution','1')",
        [],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn session_upgrade_keeps_historical_catalog_events_readable() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE actors(id TEXT PRIMARY KEY,record TEXT); CREATE TABLE events(seq INTEGER PRIMARY KEY,record TEXT);").unwrap();
        for (seq, id) in [(1, "core"), (2, "worker")] {
            let event = json!({"type":"actor_changed","actor":{
                "id":id,"parent_id":null,"conversation_url":format!("/actors/{id}"),
                "name":"original name","status":"archived","apps":[],"created_at_ms":10,"updated_at_ms":20
            }});
            db.execute(
                "INSERT INTO events VALUES(?1,?2)",
                params![seq, event.to_string()],
            )
            .unwrap();
        }
        let tx = db.transaction().unwrap();
        session_ownership(&tx).unwrap();
        session_ownership(&tx).unwrap();
        tx.commit().unwrap();
        let records = db
            .prepare("SELECT record FROM events ORDER BY seq")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for (record, role) in records.iter().zip([
            crate::actors::ActorRole::Session,
            crate::actors::ActorRole::Worker,
        ]) {
            let crate::actors::ActorEvent::ActorChanged { actor } =
                serde_json::from_str(record).unwrap()
            else {
                panic!("actor event")
            };
            assert_eq!(actor.session_id, "core");
            assert_eq!(actor.role, role);
            assert_eq!(actor.name, "original name");
            assert_eq!(actor.status, crate::actors::ActorStatus::Archived);
            assert_eq!((actor.created_at_ms, actor.updated_at_ms), (10, 20));
        }
    }

    #[test]
    fn retired_guest_requests_and_reviews_cannot_execute_as_owner_after_upgrade() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE stage_public_meta(key TEXT PRIMARY KEY,value TEXT);
            CREATE TABLE messages(id TEXT,status TEXT,record TEXT);
            CREATE TABLE approvals(message_id TEXT,record TEXT);",
        )
        .unwrap();
        for (id, origin, status) in [
            ("owner", Value::Null, "queued"),
            ("guest", json!("former-access"), "queued"),
            ("running", json!("former-access"), "running"),
            ("archived", json!("former-access"), "completed"),
        ] {
            let record =
                json!({"origin_share_id":origin,"status":status,"content":"retain original input"});
            db.execute(
                "INSERT INTO messages VALUES(?1,?2,?3)",
                params![
                    id,
                    serde_json::to_string(status).unwrap(),
                    record.to_string()
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO approvals VALUES(?1,?2)",
                params![id, json!({"decision":"pending"}).to_string()],
            )
            .unwrap();
        }
        let tx = db.transaction().unwrap();
        retire_guest_execution(&tx, 123).unwrap();
        tx.commit().unwrap();
        let record = |id: &str| -> Value {
            serde_json::from_str(
                &db.query_row("SELECT record FROM messages WHERE id=?1", [id], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(record("owner")["status"], "queued");
        assert_eq!(record("archived")["status"], "completed");
        for id in ["guest", "running"] {
            let value = record(id);
            assert_eq!(value["status"], "interrupted");
            assert_eq!(value["cancel_requested"], true);
            assert_eq!(value["content"], "retain original input");
            assert_eq!(
                db.query_row(
                    "SELECT json_extract(record,'$.decision') FROM approvals WHERE message_id=?1",
                    [id],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
                "cancelled"
            );
        }
        assert_eq!(
            db.query_row(
                "SELECT json_extract(record,'$.decision') FROM approvals WHERE message_id='owner'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "pending"
        );
    }
}

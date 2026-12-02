//! Telegram Bot API group text ingress. The webhook secret is never a controller lease.
use crate::{Actor, ThreadId, ThreadTopic, deployment, threads};
use anyhow::{Result, ensure};
use ring::hmac;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub(crate) const PATH: &str = "/v1/telegram/{connection}";
pub(crate) const SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";
pub(crate) const MAX_BODY: usize = 65536;
const DOMAIN: &[u8] = b"Daat Locus Telegram webhook v1";

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS telegram_groups(
 id INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, chat INTEGER NOT NULL UNIQUE CHECK(chat<0));
CREATE TABLE IF NOT EXISTS telegram_webhook_keys(
 connection INTEGER PRIMARY KEY REFERENCES telegram_groups(id), epoch INTEGER NOT NULL, verifier BLOB NOT NULL);";

#[derive(Serialize, Deserialize)]
pub struct Webhook {
    pub connection: u64,
    pub thread: ThreadId,
    pub secret_token: String,
}

pub(crate) struct Binding {
    pub id: u64,
    pub core: Actor,
    pub chat: i64,
}

impl Binding {
    pub fn topic(&self) -> ThreadTopic {
        ThreadTopic {
            domain: "telegram".into(),
            key: self.chat.to_string(),
        }
    }
}

pub(crate) fn provision(db: &Connection, epoch: u64, core: Actor, chat: i64) -> Result<Webhook> {
    ensure!(chat < 0, "Expected a negative Telegram group ID");
    db.execute(
        "INSERT INTO telegram_groups(core,chat) VALUES(?1,?2) ON CONFLICT(chat) DO NOTHING",
        params![core, chat],
    )?;
    let (id, owner): (u64, Actor) = db.query_row(
        "SELECT id,core FROM telegram_groups WHERE chat=?1",
        [chat],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    ensure!(
        owner == core,
        "Telegram group is already bound to another Session"
    );
    let binding = Binding { id, core, chat };
    let thread = threads::open_topic(db, core, &binding.topic())?;
    let secret_token = deployment::random()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let tag = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, secret_token.as_bytes()),
        DOMAIN,
    );
    db.execute(
        "INSERT INTO telegram_webhook_keys VALUES(?1,?2,?3) ON CONFLICT(connection) DO UPDATE
        SET epoch=excluded.epoch,verifier=excluded.verifier",
        params![id, epoch, tag.as_ref()],
    )?;
    Ok(Webhook {
        connection: id,
        thread,
        secret_token,
    })
}

pub(crate) fn authenticate(db: &Connection, id: u64, token: &str) -> Result<Option<Binding>> {
    if !(1..=i64::MAX as u64).contains(&id) || !valid_token(token) {
        return Ok(None);
    }
    let stored = db.query_row("SELECT g.core,g.chat,k.verifier FROM telegram_groups g
        JOIN telegram_webhook_keys k ON g.id=k.connection JOIN execution_authority a ON a.id=1 AND a.epoch=k.epoch
        WHERE g.id=?1 AND NOT EXISTS(SELECT 1 FROM portable_execution_seal)", [id],
        |r| Ok((r.get::<_,Actor>(0)?,r.get::<_,i64>(1)?,r.get::<_,Vec<u8>>(2)?))).optional()?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, token.as_bytes());
    Ok(stored
        .filter(|(_, _, verifier)| hmac::verify(&key, DOMAIN, verifier).is_ok())
        .map(|(core, chat, _)| Binding { id, core, chat }))
}

pub(crate) fn valid_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) enum Delivery {
    Accepted,
    Denied,
    Malformed,
    Unavailable,
}

#[derive(Deserialize)]
pub(crate) struct Update {
    #[serde(rename = "update_id")]
    _update_id: i64,
    pub message: Option<Message>,
}

#[derive(Deserialize)]
pub(crate) struct Message {
    pub message_id: i64,
    chat: Chat,
    from: Option<Sender>,
    sender_chat: Option<Chat>,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct Sender {
    id: i64,
    is_bot: bool,
}

impl Message {
    pub(crate) fn group_text(&self, binding: &Binding) -> Option<&str> {
        let text = self.text.as_deref()?;
        (self.chat.id == binding.chat
            && matches!(self.chat.kind.as_str(), "group" | "supergroup")
            && self.message_id > 0
            && self.sender_chat.is_none()
            && self
                .from
                .as_ref()
                .is_some_and(|sender| sender.id > 0 && !sender.is_bot)
            && (1..=16384).contains(&text.len()))
        .then_some(text)
    }
}

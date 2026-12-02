//! Postmark Inbound Message Stream webhook. Basic auth authenticates the
//! configured stream, not the sender named in a mail header.
use crate::{Actor, ThreadId, ThreadTopic, deployment, threads};
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::hmac;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

pub(crate) const PATH: &str = "/v1/postmark/{connection}";
pub(crate) const MAX_BODY: usize = 262_144;
const USERNAME: &str = "dl";
const PASSWORD_BYTES: usize = 64;
const DOMAIN: &[u8] = b"Daat Locus Postmark inbound webhook v1";

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS postmark_mailboxes(
 id INTEGER PRIMARY KEY AUTOINCREMENT, core INTEGER NOT NULL, recipient TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS postmark_webhook_keys(
 connection INTEGER PRIMARY KEY REFERENCES postmark_mailboxes(id), epoch INTEGER NOT NULL, verifier BLOB NOT NULL);";

#[derive(Serialize, Deserialize)]
pub struct Webhook {
    pub connection: u64,
    pub thread: ThreadId,
    pub username: String,
    pub password: String,
}

pub(crate) struct Binding {
    pub connection: u64,
    pub core: Actor,
    pub recipient: String,
}

impl Binding {
    pub fn topic(&self) -> ThreadTopic {
        ThreadTopic {
            domain: "postmark".into(),
            key: self.recipient.clone(),
        }
    }
}

fn supported_mailbox(address: &str) -> bool {
    (1..=254).contains(&address.len())
        && address.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && !domain.is_empty() && !domain.contains('@')
        })
        && address
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_+@".contains(&b))
}

pub(crate) fn provision(
    db: &Connection,
    epoch: u64,
    core: Actor,
    recipient: String,
) -> Result<Webhook> {
    ensure!(
        supported_mailbox(&recipient),
        "Expected one supported ASCII Postmark recipient address"
    );
    db.execute("INSERT INTO postmark_mailboxes(core,recipient) VALUES(?1,?2) ON CONFLICT(recipient) DO NOTHING", params![core,recipient])?;
    let (connection, owner): (u64, Actor) = db.query_row(
        "SELECT id,core FROM postmark_mailboxes WHERE recipient=?1",
        [&recipient],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    ensure!(
        owner == core,
        "Postmark recipient is already bound to another Session"
    );
    let binding = Binding {
        connection,
        core,
        recipient,
    };
    let thread = threads::open_topic(db, core, &binding.topic())?;
    let password = deployment::random()?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let tag = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, password.as_bytes()),
        DOMAIN,
    );
    db.execute(
        "INSERT INTO postmark_webhook_keys VALUES(?1,?2,?3) ON CONFLICT(connection) DO UPDATE
        SET epoch=excluded.epoch,verifier=excluded.verifier",
        params![connection, epoch, tag.as_ref()],
    )?;
    Ok(Webhook {
        connection,
        thread,
        username: USERNAME.into(),
        password,
    })
}

pub(crate) fn basic_password(header: &str) -> Option<String> {
    let (scheme, encoded) = header.split_once(' ')?;
    // Only the generated `dl:<64 hex digits>` credential is supported.
    if !scheme.eq_ignore_ascii_case("basic")
        || encoded.len() != (USERNAME.len() + 1 + PASSWORD_BYTES).div_ceil(3) * 4
    {
        return None;
    }
    let decoded = STANDARD.decode(encoded).ok()?;
    let (name, password) = std::str::from_utf8(&decoded).ok()?.split_once(':')?;
    (name == USERNAME
        && password.len() == PASSWORD_BYTES
        && password
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| password.to_owned())
}

pub(crate) fn authenticate(
    db: &Connection,
    connection: u64,
    password: &str,
) -> Result<Option<Binding>> {
    if !(1..=i64::MAX as u64).contains(&connection) {
        return Ok(None);
    }
    let row = db.query_row("SELECT m.core,m.recipient,k.verifier FROM postmark_mailboxes m
        JOIN postmark_webhook_keys k ON m.id=k.connection JOIN execution_authority a ON a.id=1 AND a.epoch=k.epoch
        WHERE m.id=?1 AND NOT EXISTS(SELECT 1 FROM portable_execution_seal)", [connection],
        |row| Ok((row.get::<_,Actor>(0)?,row.get::<_,String>(1)?,row.get::<_,Vec<u8>>(2)?))).optional()?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, password.as_bytes());
    Ok(row
        .filter(|(_, _, verifier)| hmac::verify(&key, DOMAIN, verifier).is_ok())
        .map(|(core, recipient, _)| Binding {
            connection,
            core,
            recipient,
        }))
}

#[derive(Deserialize)]
pub(crate) struct Message<'a> {
    #[serde(rename = "OriginalRecipient", borrow)]
    original_recipient: std::borrow::Cow<'a, str>,
    #[serde(rename = "MessageID", borrow)]
    pub provider_id: std::borrow::Cow<'a, str>,
    #[serde(rename = "TextBody", borrow, default)]
    text_body: std::borrow::Cow<'a, str>,
}

impl Message<'_> {
    pub fn accepted_text(&self, binding: &Binding) -> Option<&str> {
        (self.original_recipient == binding.recipient
            && (1..=128).contains(&self.provider_id.len())
            && self.provider_id.bytes().all(|b| b.is_ascii_graphic())
            && (1..=16384).contains(&self.text_body.len()))
        .then_some(&*self.text_body)
    }
}

pub(crate) enum Delivery {
    Accepted,
    Denied,
    Malformed,
    Unavailable,
}

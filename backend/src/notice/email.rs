//! SMTP translation of DL.AgentEmailNotice. A response is acceptance by the
//! configured relay, not delivery to, or reading by, the recipient.
use super::{RemoteCompletion, RemoteReceipt, title};
use crate::{
    Actor,
    agent_routing::{ActionKey, Channel, Notice, NoticePermit},
};
use anyhow::{Context, Result, ensure};
use lettre::{
    Address, Message, SmtpTransport, Transport,
    message::{Mailbox, header::ContentType},
    transport::smtp::authentication::Credentials,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::time::Duration;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS agent_email_bindings(core INTEGER PRIMARY KEY, recipient TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS agent_email_issues(
 core INTEGER NOT NULL, batch INTEGER NOT NULL, ordinal INTEGER NOT NULL,
 sender TEXT NOT NULL, recipient TEXT NOT NULL, message_id TEXT NOT NULL,
 PRIMARY KEY(core,batch,ordinal)) WITHOUT ROWID;";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpNoticeOptions {
    /// Hostname (without a scheme or port) of the trusted SMTP submission relay.
    pub relay: String,
    pub port: Option<u16>,
    pub tls: SmtpTls,
    pub sender: String,
    pub recipient: String,
    /// If supplied, credentials are used only on the TLS connection.
    pub credentials: Option<(String, String)>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmtpTls {
    Implicit,
    StartTls,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Envelope {
    pub core: Actor,
    pub sender: String,
    pub recipient: String,
    pub message_id: String,
}

pub(super) struct Target {
    sender: Address,
    recipient: Address,
    transport: SmtpTransport,
}

impl Target {
    pub(super) fn new(options: SmtpNoticeOptions) -> Result<Self> {
        ensure!(
            !options.relay.is_empty()
                && options.relay.len() <= 253
                && options
                    .relay
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'),
            "Invalid SMTP relay hostname"
        );
        let sender = mailbox(&options.sender)?;
        let recipient = mailbox(&options.recipient)?;
        let mut transport = match options.tls {
            SmtpTls::Implicit => SmtpTransport::relay(&options.relay),
            SmtpTls::StartTls => SmtpTransport::starttls_relay(&options.relay),
        }
        .context("Cannot configure SMTP relay TLS")?
        .timeout(Some(Duration::from_secs(15)));
        if let Some(port) = options.port {
            ensure!(port != 0, "Invalid SMTP relay port");
            transport = transport.port(port);
        }
        if let Some((username, password)) = options.credentials {
            ensure!(
                !username.is_empty()
                    && !password.is_empty()
                    && !username.contains('\0')
                    && !password.contains('\0'),
                "Invalid SMTP credentials"
            );
            transport = transport.credentials(Credentials::new(username, password));
        }
        Ok(Self {
            sender,
            recipient,
            transport: transport.build(),
        })
    }

    pub(super) fn recipient(&self) -> &str {
        self.recipient.as_ref()
    }

    pub(super) fn envelope(&self, core: Actor) -> Result<Envelope> {
        use std::fmt::Write;
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("SMTP Message-ID randomness unavailable"))?;
        let mut id = String::from("<dl-");
        for byte in bytes {
            write!(id, "{byte:02x}")?;
        }
        id.push_str("@dl.invalid>");
        Ok(Envelope {
            core,
            sender: self.sender.to_string(),
            recipient: self.recipient.to_string(),
            message_id: id,
        })
    }

    pub(super) fn send(&self, permit: NoticePermit, envelope: Envelope) -> RemoteCompletion {
        let (key, fence) = (permit.key, permit.issue_fence);
        if self.exchange(&permit, &envelope).is_ok() {
            RemoteCompletion::accepted(permit, RemoteReceipt::Smtp(envelope))
        } else {
            RemoteCompletion::unknown(key, fence)
        }
    }

    fn exchange(&self, permit: &NoticePermit, envelope: &Envelope) -> Result<()> {
        ensure!(
            permit.channel == Channel::Email
                && permit.key.core == envelope.core
                && AsRef::<str>::as_ref(&self.sender) == envelope.sender
                && self.recipient() == envelope.recipient
                && allowed(permit.kind, &permit.text),
            "Invalid SMTP notice permit"
        );
        let message = Message::builder()
            .from(Mailbox::new(None, self.sender.clone()))
            .to(Mailbox::new(None, self.recipient.clone()))
            .subject(title(permit.kind))
            .message_id(Some(envelope.message_id.clone()))
            .header(ContentType::TEXT_PLAIN)
            .body(permit.text.clone())?;
        // No pool and no retry. lettre returns the response to the message DATA.
        let response = self.transport.send(&message)?;
        ensure!(
            u16::from(response.code()) == 250,
            "SMTP relay did not confirm acceptance"
        );
        Ok(())
    }
}

fn mailbox(value: &str) -> Result<Address> {
    ensure!(
        (1..=254).contains(&value.len())
            && value.bytes().all(|c| c.is_ascii_graphic())
            && value.bytes().filter(|&b| b == b'@').count() == 1
            && !value.contains(['<', '>', ',', ';', '"', '(', ')', '\\']),
        "Use a single SMTP mailbox address"
    );
    value.parse().context("Invalid SMTP mailbox address")
}

pub(crate) fn allowed(kind: Notice, text: &str) -> bool {
    kind != Notice::Progress && (1..=4096).contains(&text.len())
}

pub(crate) fn bind(db: &mut Connection, core: Actor, address: &str) -> Result<()> {
    let tx = db.transaction()?;
    bind_in(&tx, core, address)?;
    tx.commit()?;
    Ok(())
}

/// AgentEmailNotice.acceptsBinding: the host may change the recipient. An
/// issued notice keeps the envelope journaled with it (`stage`/`confirms`).
pub(crate) fn bind_in(db: &Connection, core: Actor, address: &str) -> Result<()> {
    db.execute(
        "INSERT INTO agent_email_bindings VALUES (?1,?2)
         ON CONFLICT(core) DO UPDATE SET recipient=excluded.recipient",
        params![core as i64, address],
    )?;
    Ok(())
}

fn recipient_matches(db: &Connection, core: Actor, address: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM agent_email_bindings WHERE core=?1 AND recipient=?2)",
        params![core as i64, address],
        |r| r.get(0),
    )?)
}

pub(crate) fn stage(db: &Connection, key: ActionKey, envelope: &Envelope) -> Result<bool> {
    if key.core != envelope.core
        || !(1..=128).contains(&envelope.message_id.len())
        || !recipient_matches(db, key.core, &envelope.recipient)?
    {
        return Ok(false);
    }
    db.execute(
        "INSERT INTO agent_email_issues VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            key.core as i64,
            key.batch,
            key.index,
            envelope.sender,
            envelope.recipient,
            envelope.message_id
        ],
    )?;
    Ok(true)
}

pub(crate) fn confirms(db: &Connection, key: ActionKey, envelope: &Envelope) -> Result<bool> {
    if key.core != envelope.core {
        return Ok(false);
    }
    Ok(db.query_row("SELECT sender,recipient,message_id FROM agent_email_issues WHERE core=?1 AND batch=?2 AND ordinal=?3",
        params![key.core as i64,key.batch,key.index], |r| Ok(Envelope { core:key.core,sender:r.get(0)?,recipient:r.get(1)?,message_id:r.get(2)? }))
        .optional()?.as_ref() == Some(envelope))
}

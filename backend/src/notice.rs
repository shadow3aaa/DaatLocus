//! DL.AgentNoticeOutbox: committed permits at the notification boundary.
pub(crate) mod email;
use crate::{
    agent_routing::{ActionKey, Channel, Notice, NoticePermit},
    kernel::Actor,
    store::Store,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    time::Duration,
};
use ureq::http::HeaderValue;
use url::{Host, Url};

/// Trusted host configuration for this Session's IM channel. Credentials are
/// held in memory by the host, never put in the model context or outbox.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NtfyNoticeOptions {
    pub server: String,
    pub topic: String,
    pub bearer: Option<String>,
}

/// Host-local startup settings, deliberately not a control-plane command.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionNoticeOptions {
    pub core: Actor,
    pub ntfy: Option<NtfyNoticeOptions>,
    pub smtp: Option<email::SmtpNoticeOptions>,
}

#[derive(Clone)]
struct NtfyTarget {
    server: Url,
    topic: String,
    authorization: Option<HeaderValue>,
}

impl NtfyTarget {
    fn new(options: NtfyNoticeOptions) -> Result<Self> {
        let server = Url::parse(&options.server).context("Invalid ntfy server URL")?;
        let loopback = match server.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        ensure!(
            server.host().is_some()
                && (server.scheme() == "https" || (server.scheme() == "http" && loopback))
                && server.username().is_empty()
                && server.password().is_none()
                && server.path() == "/"
                && server.query().is_none()
                && server.fragment().is_none(),
            "ntfy requires an HTTPS origin or an explicit loopback HTTP origin"
        );
        ensure!(
            (1..=64).contains(&options.topic.len())
                && options
                    .topic
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "Invalid ntfy topic"
        );
        let authorization = options
            .bearer
            .map(|token| {
                ensure!(!token.is_empty(), "Empty ntfy token");
                let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                    .context("Invalid ntfy token")?;
                value.set_sensitive(true);
                Ok::<_, anyhow::Error>(value)
            })
            .transpose()?;
        Ok(Self {
            server,
            topic: options.topic,
            authorization,
        })
    }

    fn send(self, permit: NoticePermit) -> RemoteCompletion {
        let key = permit.key;
        let fence = permit.issue_fence;
        match self.exchange(&permit) {
            Ok(id) => RemoteCompletion::accepted(permit, RemoteReceipt::Ntfy(id)),
            Err(_) => RemoteCompletion::unknown(key, fence),
        }
    }

    fn exchange(&self, permit: &NoticePermit) -> Result<String> {
        ensure!(
            permit.channel == Channel::Im && ntfy_text(permit.kind, &permit.text),
            "Invalid ntfy notice"
        );
        let agent = ntfy_agent();
        let mut request = agent.post(self.server.as_str());
        if let Some(value) = &self.authorization {
            request = request.header("Authorization", value.clone());
        }
        let title = title(permit.kind);
        let mut response = request.send_json(NtfyPublish {
            topic: &self.topic,
            message: &permit.text,
            title,
        })?;
        ensure!(
            response.status() == ureq::http::StatusCode::OK,
            "ntfy did not acknowledge publication"
        );
        let reader = response.body_mut().with_config().limit(16 * 1024).reader();
        let strict = serde_json::from_reader::<_, crate::agent_tool::StrictValue>(reader)?;
        let reply: NtfyReply = serde_json::from_value(strict.0)?;
        ensure!(
            (1..=128).contains(&reply.id.len())
                && reply.id.bytes().all(|c| c.is_ascii_alphanumeric())
                && reply.event == "message"
                && reply.topic == self.topic
                && reply.title == title
                && reply.message == permit.text,
            "ntfy acknowledgement does not match the issued notice"
        );
        Ok(reply.id)
    }
}

fn ntfy_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .into()
}

fn ntfy_text(kind: Notice, text: &str) -> bool {
    kind != Notice::Progress && (1..=4096).contains(&text.len())
}

fn title(kind: Notice) -> &'static str {
    match kind {
        Notice::Ready => "DL: Result ready",
        Notice::Decision => "DL: Decision needed",
        Notice::Blocked => "DL: Unable to complete",
        Notice::Progress => "DL: Progress",
    }
}

#[derive(Serialize)]
struct NtfyPublish<'a> {
    topic: &'a str,
    message: &'a str,
    title: &'a str,
}

#[derive(Deserialize)]
struct NtfyReply {
    id: String,
    event: String,
    topic: String,
    title: String,
    message: String,
}

/// Positive receipt construction is private to the request/response adapter.
pub(crate) enum RemoteReceipt {
    Ntfy(String),
    Smtp(email::Envelope),
}

pub(crate) struct RemoteCompletion {
    key: ActionKey,
    fence: u64,
    accepted: Option<(NoticePermit, RemoteReceipt)>,
}

impl RemoteCompletion {
    fn accepted(permit: NoticePermit, receipt: RemoteReceipt) -> Self {
        Self {
            key: permit.key,
            fence: permit.issue_fence,
            accepted: Some((permit, receipt)),
        }
    }
    fn unknown(key: ActionKey, fence: u64) -> Self {
        Self {
            key,
            fence,
            accepted: None,
        }
    }

    pub(crate) fn issue(&self) -> (ActionKey, u64) {
        (self.key, self.fence)
    }

    pub(crate) fn receipt(&self) -> Option<(&NoticePermit, &RemoteReceipt)> {
        self.accepted
            .as_ref()
            .map(|(permit, receipt)| (permit, receipt))
    }
}

#[derive(Default)]
pub(crate) struct NoticeRunner {
    ntfy: BTreeMap<Actor, NtfyTarget>,
    smtp: BTreeMap<Actor, Arc<email::Target>>,
    after: Option<Actor>,
    local: Option<NoticePermit>,
    remote: Option<(ActionKey, u64, mpsc::Receiver<RemoteCompletion>)>,
    returned: Option<RemoteCompletion>,
}

impl NoticeRunner {
    pub(crate) fn provision(
        &mut self,
        s: &mut Store,
        routes: Vec<SessionNoticeOptions>,
    ) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        let mut ntfy = BTreeMap::new();
        let mut smtp = BTreeMap::new();
        for options in routes {
            let core = options.core;
            ensure!(
                s.active_session(core),
                "Notification Session is unavailable"
            );
            ensure!(seen.insert(core), "Duplicate notification Session");
            if let Some(options) = options.ntfy {
                ntfy.insert(core, NtfyTarget::new(options)?);
            }
            if let Some(options) = options.smtp {
                smtp.insert(core, Arc::new(email::Target::new(options)?));
            }
        }
        // Validate every route before binding an address; publish no live
        // targets until the guarded startup transaction has committed.
        s.bind_startup_notice_recipients(
            smtp.iter()
                .map(|(&core, target)| (core, target.recipient())),
        )?;
        self.ntfy = ntfy;
        self.smtp = smtp;
        Ok(())
    }

    pub(crate) fn configure(
        &mut self,
        core: Actor,
        options: Option<NtfyNoticeOptions>,
    ) -> Result<()> {
        if let Some(options) = options {
            self.ntfy.insert(core, NtfyTarget::new(options)?);
        } else {
            self.ntfy.remove(&core);
        }
        Ok(())
    }

    pub(crate) fn im_configured(&self, core: Actor) -> bool {
        self.ntfy.contains_key(&core)
    }

    pub(crate) fn configure_smtp(
        &mut self,
        s: &mut Store,
        core: Actor,
        options: Option<email::SmtpNoticeOptions>,
    ) -> Result<()> {
        if let Some(options) = options {
            let target = email::Target::new(options)?;
            s.bind_email_recipient(core, target.recipient())?;
            self.smtp.insert(core, Arc::new(target));
        } else {
            self.smtp.remove(&core);
        }
        Ok(())
    }

    pub(crate) fn clear_smtp(&mut self) {
        self.smtp.clear();
    }

    pub(crate) fn routes_ready(&self, core: Actor) -> crate::agent_routing::NoticeRoutesReady {
        crate::agent_routing::NoticeRoutesReady {
            im: self.im_configured(core),
            email: self.smtp.contains_key(&core),
        }
    }

    fn allowed(&self, core: Actor, kind: Notice, channel: Channel, text: &str) -> bool {
        match channel {
            Channel::Conversation => !text.is_empty(),
            Channel::Im => self.im_configured(core) && ntfy_text(kind, text),
            Channel::Email => self.smtp.contains_key(&core) && email::allowed(kind, text),
            Channel::PullComment => false,
        }
    }

    fn next(&self, s: &Store, after: Option<Actor>) -> Result<Option<ActionKey>> {
        s.next_notice(after, |core, kind, channel, text| {
            self.allowed(core, kind, channel, text)
        })
    }

    pub(crate) fn needs_pump(&self, s: &Store) -> bool {
        self.remote.is_some()
            || self.local.is_some()
            || self.returned.is_some()
            || self.next(s, None).is_ok_and(|action| action.is_some())
    }

    pub(crate) fn pump(&mut self, s: &mut Store) -> Result<()> {
        if let Some(permit) = &self.local {
            s.deliver_conversation_notice(permit)?;
            self.local = None;
            return Ok(());
        }
        if let Some(completion) = &self.returned {
            s.settle_remote_notice(completion)?;
            self.returned = None;
            return Ok(());
        }
        if let Some((key, fence, rx)) = &self.remote {
            let completion = match rx.try_recv() {
                Ok(value) => value,
                Err(mpsc::TryRecvError::Empty) => return Ok(()),
                Err(mpsc::TryRecvError::Disconnected) => RemoteCompletion::unknown(*key, *fence),
            };
            self.remote = None;
            self.returned = Some(completion);
            return self.pump(s);
        }
        let key = match self.next(s, self.after)? {
            Some(key) => Some(key),
            None if self.after.is_some() => self.next(s, None)?,
            None => None,
        };
        let Some(key) = key else {
            return Ok(());
        };
        let generation = s.generation;
        let row = s.agent_router(key.core).head_action()?;
        if row.is_some_and(|row| {
            row.key == key
                && matches!(
                    row.decision,
                    crate::agent_routing::Decision::Tell {
                        channel: Channel::Email,
                        ..
                    }
                )
        }) {
            let Some(target) = self.smtp.get(&key.core).cloned() else {
                return Ok(());
            };
            let envelope = target.envelope(key.core)?;
            let Some(permit) = s
                .agent_router(key.core)
                .claim_email(key, generation, &envelope)?
            else {
                return Ok(());
            };
            self.after = Some(key.core);
            self.spawn_remote(key, generation, "dl-smtp", move || {
                target.send(permit, envelope)
            });
            return Ok(());
        }
        let Some(permit) =
            s.agent_router(key.core)
                .claim_notice(key, generation, |kind, channel, text| {
                    self.allowed(key.core, kind, channel, text)
                })?
        else {
            return Ok(());
        };
        self.after = Some(key.core);
        if permit.channel == Channel::Conversation {
            self.local = Some(permit);
            return self.pump(s);
        }
        let Some(target) = self.ntfy.get(&key.core).cloned() else {
            self.returned = Some(RemoteCompletion::unknown(key, generation));
            return self.pump(s);
        };
        self.spawn_remote(key, generation, "dl-ntfy", move || target.send(permit));
        Ok(())
    }

    fn spawn_remote(
        &mut self,
        key: ActionKey,
        generation: u64,
        name: &str,
        send: impl FnOnce() -> RemoteCompletion + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        match std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _ = tx.send(send());
            }) {
            Ok(_) => self.remote = Some((key, generation, rx)),
            Err(_) => self.returned = Some(RemoteCompletion::unknown(key, generation)),
        }
    }
}

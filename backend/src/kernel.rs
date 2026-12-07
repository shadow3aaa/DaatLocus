//! DL.Model, Runtime.Guard, OwnerView.publicFact. Chronological incremental folds.
use serde::{Deserialize, Serialize, Serializer, ser::SerializeStruct};
use std::collections::{BTreeMap, BTreeSet};

pub type Actor = u64;
pub type ProjectId = u64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStatus {
    #[default]
    Active,
    Archived,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SessionBinding {
    Unbound,
    Folder(ProjectId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub core: Actor,
    pub title: String,
    pub binding: SessionBinding,
    pub status: SessionStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub folder: String,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Request {
    pub core: Actor,
    pub key: u64,
    pub children: Vec<u64>,
}
impl Request {
    pub fn root(core: Actor, key: u64) -> Self {
        Self {
            core,
            key,
            children: vec![],
        }
    }
    pub fn child(&self, key: u64) -> Self {
        let mut r = self.clone();
        r.children.push(key);
        r
    }
    pub fn parent(&self) -> Option<Self> {
        let mut p = self.clone();
        p.children.pop()?;
        Some(p)
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Body {
    pub text: String,
    pub attachments: Vec<u64>,
    pub constraints: Vec<String>,
    /// Explicit references attached to this request by the host, not parsed from text.
    #[serde(default)]
    pub thread_refs: Vec<crate::ThreadLink>,
}

impl Serialize for Body {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Keep the journal JSON unchanged; positional checkpoints cannot omit a field.
        let include_refs = !serializer.is_human_readable() || !self.thread_refs.is_empty();
        let mut body = serializer.serialize_struct("Body", 3 + usize::from(include_refs))?;
        body.serialize_field("text", &self.text)?;
        body.serialize_field("attachments", &self.attachments)?;
        body.serialize_field("constraints", &self.constraints)?;
        if include_refs {
            body.serialize_field("thread_refs", &self.thread_refs)?;
        }
        body.end()
    }
}

impl Body {
    pub(crate) fn for_child(&self, text: String) -> Self {
        Self {
            text,
            attachments: self.attachments.clone(),
            constraints: self.constraints.clone(),
            thread_refs: Vec::new(),
        }
    }
}
impl From<String> for Body {
    fn from(text: String) -> Self {
        Self {
            text,
            ..Default::default()
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Call {
    pub request: Request,
    pub serial: u64,
    pub resource: u64,
    pub action: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Success(Body),
    Failure(String),
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Queued,
    Running,
    Waiting(String),
    Resumable(u64),
    Finished(Outcome),
    Cancelled,
}
impl Phase {
    pub fn live(&self) -> bool {
        !matches!(self, Self::Finished(_) | Self::Cancelled)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Notice {
    Progress(String),
    Result(Outcome),
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Destination {
    Owner(Actor),
    Actor(Actor),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub actor: Actor,
    pub slot: u64,
    pub epoch: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cause {
    Signal(Turn, String),
    Interrupted,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    NewSession(Actor, SessionBinding),
    RenameSession(Actor, String),
    MoveSession(Actor, SessionBinding),
    ArchiveSession(Actor),
    RestoreSession(Actor),
    CreateProject(ProjectId, String, String),
    RenameProject(ProjectId, String),
    StoreConnection(bool),
    CancelIntent(Request),
    CancelAck(Request),
    RegisterCall(Call),
    WaitFor(Request, String, Turn),
    DeviceReply(Call, Outcome),
    CommitInput(Actor, u64, Body),
    Accept(Actor, u64, Body, Request),
    Reply(Request, Body, Turn),
    Spawn(Actor, Actor),
    Delegate(Request, Request, Actor, Body, Turn),
    Follow(Request, Actor, Body),
    Publish(Request, Destination, Notice, Turn),
    Tick(Actor),
    StartWork(Request),
    EndTurn(Turn),
    Wake(Request, Actor, u64, u64, Cause),
    ReceiptAck(Call, Outcome),
    Cancel(Request),
    Issue(Call),
    Receive(Call, Outcome),
    Propose(Call, Turn),
    AuthorityUpdate,
    Restart,
    ReviseMessage(Actor, u64, usize, String),
    RedoFrom(Actor, u64, usize, u64, String),
}
impl Event {
    pub fn public(&self) -> bool {
        use Event::*;
        matches!(
            self,
            NewSession(..)
                | RenameSession(..)
                | MoveSession(..)
                | ArchiveSession(_)
                | RestoreSession(_)
                | CreateProject(..)
                | RenameProject(..)
                | CommitInput(..)
                | Accept(..)
                | Delegate(..)
                | Tick(_)
                | WaitFor(..)
                | Wake(..)
                | Reply(..)
                | Follow(..)
                | Publish(..)
                | Cancel(_)
                | RegisterCall(_)
                | Receive(..)
                | ReviseMessage(..)
                | RedoFrom(..)
        )
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub actor: Actor,
    pub slot: u64,
    pub body: Body,
    pub phase: Phase,
    pub wait: Option<(Turn, String)>,
    pub answers: Vec<Body>,
    pub inbox: Vec<Body>,
    pub notices: Vec<Notice>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Queue {
    tickets: Vec<Request>,
    served: usize,
    pub active: Option<Turn>,
}
impl Queue {
    pub fn tail(&self) -> u64 {
        self.tickets.len() as u64
    }
    pub fn pending(&self) -> bool {
        self.served < self.tickets.len() && self.active.is_none()
    }
}
pub trait Resources {
    fn available(&self, c: &Call) -> bool;
    fn authorized(&self, rev: u64, c: &Call) -> bool;
    fn receipt(&self, c: &Call, o: &Outcome) -> bool;
    fn satisfied(&self, r: &Request, t: Turn, why: &str) -> bool;
}

/// Materialized indexes for Runtime.revisedText and Editing.hidden.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct EditIndex {
    texts: BTreeMap<(Actor, u64, usize), String>,
    cuts: BTreeMap<Actor, BTreeMap<u64, u64>>,
}

pub(crate) fn in_cut(core: Actor, cut: u64, fresh: u64, r: &Request) -> bool {
    r.core == core && cut <= r.key && r.key < fresh
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Kernel {
    pub length: u64,
    pub highest: Actor,
    pub sessions: BTreeSet<Actor>,
    pub workers: BTreeMap<Actor, Actor>,
    pub jobs: BTreeMap<Request, Job>,
    pub queues: BTreeMap<Actor, Queue>,
    pub intents: BTreeSet<Request>,
    pub proposals: BTreeSet<Call>,
    pub registered: BTreeSet<Call>,
    permits: BTreeSet<Call>,
    pub issued: BTreeSet<Call>,
    arrived: BTreeMap<Call, Outcome>,
    pub confirmed: BTreeMap<Call, Outcome>,
    pub policy_rev: u64,
    offline: bool,
    pub session_records: BTreeMap<Actor, Session>,
    pub projects: BTreeMap<ProjectId, Project>,
    pub highest_project: ProjectId,
    #[serde(skip)]
    pub(crate) edits: EditIndex,
}
impl Kernel {
    pub(crate) fn superseded(&self, r: &Request) -> bool {
        self.edits
            .cuts
            .get(&r.core)
            .and_then(|cuts| cuts.range(..=r.key).next_back())
            .is_some_and(|(_, end)| r.key < *end)
    }

    pub(crate) fn body_at(&self, r: &Request, ordinal: usize) -> Option<&Body> {
        let job = self.jobs.get(r)?;
        match ordinal {
            0 => Some(&job.body),
            n => job.inbox.get(n - 1),
        }
    }

    fn revision(&self, r: &Request, ordinal: usize) -> Option<&str> {
        if !r.children.is_empty() {
            return None;
        }
        self.edits
            .texts
            .get(&(r.core, r.key, ordinal))
            .map(String::as_str)
    }

    pub(crate) fn effective<'a>(
        &'a self,
        r: &Request,
        ordinal: usize,
        body: &'a Body,
    ) -> std::borrow::Cow<'a, Body> {
        match self.revision(r, ordinal) {
            Some(text) => std::borrow::Cow::Owned(Body {
                text: text.into(),
                ..body.clone()
            }),
            None => std::borrow::Cow::Borrowed(body),
        }
    }

    pub(crate) fn apply_revised_text(&self, r: &Request, ordinal: usize, body: &mut Body) {
        if let Some(text) = self.revision(r, ordinal) {
            text.clone_into(&mut body.text);
        }
    }

    pub(crate) fn inputs<'a>(
        &'a self,
        r: &Request,
        job: &'a Job,
    ) -> impl Iterator<Item = std::borrow::Cow<'a, Body>> {
        let r = r.clone();
        std::iter::once(&job.body)
            .chain(&job.inbox)
            .enumerate()
            .map(move |(i, body)| self.effective(&r, i, body))
    }

    pub(crate) fn editable(&self, r: &Request, ordinal: usize, text: &str) -> bool {
        r.children.is_empty()
            && self.sessions.contains(&r.core)
            && !self.superseded(r)
            && self.body_at(r, ordinal).is_some_and(|body| {
                text != self.revision(r, ordinal).unwrap_or(&body.text)
                    && (!text.is_empty() || !body.attachments.is_empty())
            })
    }

    pub(crate) fn owning_turn(&self, r: &Request, job: &Job) -> Option<Turn> {
        self.queues
            .get(&job.actor)?
            .active
            .filter(|&t| self.owns(r, t))
    }

    pub(crate) fn has_unsettled_cut(&self, core: Actor, cut: u64, fresh: u64) -> bool {
        self.registered
            .iter()
            .any(|c| in_cut(core, cut, fresh, &c.request) && !self.confirmed.contains_key(c))
    }

    fn valid_binding(&self, binding: SessionBinding) -> bool {
        match binding {
            SessionBinding::Unbound => true,
            SessionBinding::Folder(id) => self.projects.contains_key(&id),
        }
    }
    pub fn owns(&self, r: &Request, t: Turn) -> bool {
        self.queues.get(&t.actor).and_then(|q| q.active) == Some(t)
            && self
                .jobs
                .get(r)
                .is_some_and(|j| (j.actor, j.slot) == (t.actor, t.slot))
    }
    pub(crate) fn online(&self) -> bool {
        !self.offline
    }
    pub fn destination(&self, r: &Request) -> Option<Destination> {
        match r.parent() {
            None => Some(Destination::Owner(r.core)),
            Some(p) => Some(Destination::Actor(self.jobs.get(&p)?.actor)),
        }
    }
    pub fn allows(&self, e: &Event, d: &impl Resources) -> bool {
        use Event::*;
        let up = !self.offline;
        let admissible = |a: &Actor, k: u64, b: &Body| {
            up && self.sessions.contains(a)
                && self
                    .jobs
                    .get(&Request::root(*a, k))
                    .is_none_or(|j| &j.body == b)
        };
        let live = |r: &Request| self.jobs.get(r).is_some_and(|j| j.phase.live());
        let access = |c: &Call| {
            self.jobs
                .get(&c.request)
                .is_some_and(|j| self.workers.get(&j.actor) == Some(&c.request.core))
        };
        match e {
            NewSession(a, binding) => up && *a > self.highest && self.valid_binding(*binding),
            RenameSession(a, title) => up && self.sessions.contains(a) && !title.is_empty(),
            MoveSession(a, binding) => {
                up && self.sessions.contains(a) && self.valid_binding(*binding)
            }
            ArchiveSession(a) | RestoreSession(a) => up && self.sessions.contains(a),
            CreateProject(id, name, folder) => {
                up && *id > self.highest_project && !name.is_empty() && !folder.is_empty()
            }
            RenameProject(id, name) => up && self.projects.contains_key(id) && !name.is_empty(),
            CommitInput(a, k, b) => admissible(a, *k, b),
            Accept(a, k, b, r) => r == &Request::root(*a, *k) && admissible(a, *k, b),
            Spawn(a, w) => up && self.sessions.contains(a) && *w > self.highest,
            Delegate(p, r, w, _, t) => {
                up && live(p)
                    && self.owns(p, *t)
                    && r.parent().as_ref() == Some(p)
                    && self.workers.get(w) == Some(&p.core)
                    && !self.jobs.contains_key(r)
            }
            Reply(r, _, t) => up && live(r) && self.owns(r, *t) && r.children.is_empty(),
            Follow(r, w, _) => up && live(r) && self.jobs[r].actor == *w,
            Publish(r, d, _, t) => {
                up && live(r) && self.owns(r, *t) && self.destination(r).as_ref() == Some(d)
            }
            WaitFor(r, _, t) => {
                up && self.jobs.get(r).is_some_and(|j| j.phase == Phase::Running)
                    && self.owns(r, *t)
            }
            CancelIntent(r) => live(r),
            Cancel(r) => up && live(r) && self.intents.contains(r),
            CancelAck(r) => self
                .jobs
                .get(r)
                .is_some_and(|j| j.phase == Phase::Cancelled),
            Propose(c, t) => up && live(&c.request) && self.owns(&c.request, *t),
            RegisterCall(c) => {
                up && live(&c.request)
                    && access(c)
                    && self.proposals.contains(c)
                    && !self.registered.contains(c)
                    && d.authorized(self.policy_rev, c)
            }
            Issue(c) => {
                live(&c.request)
                    && access(c)
                    && self.proposals.contains(c)
                    && self.permits.contains(c)
                    && !self.issued.contains(c)
                    && d.available(c)
                    && d.authorized(self.policy_rev, c)
            }
            DeviceReply(c, o) => self.issued.contains(c) && d.receipt(c, o),
            Receive(c, o) => {
                up && self.issued.contains(c)
                    && self.arrived.get(c) == Some(o)
                    && self.confirmed.get(c) != Some(o)
            }
            ReceiptAck(c, o) => self.confirmed.get(c) == Some(o),
            Tick(a) => up && self.queues.get(a).is_some_and(Queue::pending),
            StartWork(_) => false,
            EndTurn(t) => self.queues.get(&t.actor).and_then(|q| q.active) == Some(*t),
            Wake(r, a, slot, k, c) => {
                up && self.jobs.get(r).is_some_and(|j| {
                    j.actor == *a
                        && j.slot == *slot
                        && self.queues[a].tail() == *k
                        && match c {
                            Cause::Interrupted => {
                                j.phase == Phase::Running
                                    && !self.queues[a].active.is_some_and(|t| self.owns(r, t))
                            }
                            Cause::Signal(t, why) => {
                                j.phase == Phase::Waiting(why.clone())
                                    && j.wait.as_ref() == Some(&(*t, why.clone()))
                                    && d.satisfied(r, *t, why)
                            }
                        }
                })
            }
            StoreConnection(_) | Restart | AuthorityUpdate => true,
            ReviseMessage(a, k, n, text) => up && self.editable(&Request::root(*a, *k), *n, text),
            RedoFrom(a, cut, n, fresh, text) => {
                up && self.editable(&Request::root(*a, *cut), *n, text)
                    && cut < fresh
                    && self.length.checked_add(1) == Some(*fresh)
                    && !self.jobs.contains_key(&Request::root(*a, *fresh))
                    && self
                        .jobs
                        .range(Request::root(*a, *cut)..Request::root(*a, *fresh))
                        .all(|(r, j)| !j.phase.live() && self.owning_turn(r, j).is_none())
                    && !self.has_unsettled_cut(*a, *cut, *fresh)
            }
        }
    }
    fn insert(&mut self, r: Request, a: Actor, b: &Body) {
        if !self.jobs.contains_key(&r) {
            let q = self.queues.entry(a).or_default();
            let slot = q.tail();
            q.tickets.push(r.clone());
            self.jobs.insert(
                r,
                Job {
                    actor: a,
                    slot,
                    body: b.clone(),
                    phase: Phase::Queued,
                    wait: None,
                    answers: vec![],
                    inbox: vec![],
                    notices: vec![],
                },
            );
        }
    }
    /// Called only after commit, or to materialize a previously committed prefix.
    pub fn apply(&mut self, e: &Event) {
        use Event::*;
        match e {
            NewSession(a, binding) => {
                self.sessions.insert(*a);
                self.highest = *a;
                self.session_records.insert(
                    *a,
                    Session {
                        core: *a,
                        title: format!("Session {a}"),
                        binding: *binding,
                        status: SessionStatus::Active,
                    },
                );
            }
            RenameSession(a, title) => {
                self.session_records.get_mut(a).unwrap().title = title.clone()
            }
            MoveSession(a, binding) => self.session_records.get_mut(a).unwrap().binding = *binding,
            ArchiveSession(a) => {
                self.session_records.get_mut(a).unwrap().status = SessionStatus::Archived
            }
            RestoreSession(a) => {
                self.session_records.get_mut(a).unwrap().status = SessionStatus::Active
            }
            CreateProject(id, name, folder) => {
                self.projects.insert(
                    *id,
                    Project {
                        id: *id,
                        name: name.clone(),
                        folder: folder.clone(),
                    },
                );
                self.highest_project = *id;
            }
            RenameProject(id, name) => self.projects.get_mut(id).unwrap().name = name.clone(),
            Spawn(a, w) => {
                self.workers.insert(*w, *a);
                self.highest = *w;
            }
            CommitInput(a, k, b) | Accept(a, k, b, _) => self.insert(Request::root(*a, *k), *a, b),
            Delegate(_, r, w, b, _) => self.insert(r.clone(), *w, b),
            Tick(w) => {
                let q = self.queues.get_mut(w).unwrap();
                let j = self.jobs.get_mut(&q.tickets[q.served]).unwrap();
                q.active = Some(Turn {
                    actor: *w,
                    slot: j.slot,
                    epoch: self.length,
                });
                if matches!(j.phase, Phase::Queued | Phase::Resumable(_)) {
                    j.phase = Phase::Running;
                }
                q.served += 1;
            }
            EndTurn(t) => self.queues.get_mut(&t.actor).unwrap().active = None,
            WaitFor(r, why, t) => {
                let j = self.jobs.get_mut(r).unwrap();
                j.phase = Phase::Waiting(why.clone());
                j.wait = Some((*t, why.clone()));
            }
            Wake(r, w, _, k, _) => {
                self.queues.get_mut(w).unwrap().tickets.push(r.clone());
                self.jobs.get_mut(r).unwrap().phase = Phase::Resumable(*k);
            }
            CancelIntent(r) => {
                self.intents.insert(r.clone());
            }
            Cancel(r) => self.jobs.get_mut(r).unwrap().phase = Phase::Cancelled,
            Reply(r, b, _) => self.jobs.get_mut(r).unwrap().answers.push(b.clone()),
            Follow(r, _, b) => self.jobs.get_mut(r).unwrap().inbox.push(b.clone()),
            Publish(r, _, n, _) => {
                let j = self.jobs.get_mut(r).unwrap();
                if let Notice::Result(o) = n {
                    j.phase = Phase::Finished(o.clone());
                }
                j.notices.push(n.clone());
            }
            Propose(c, _) => {
                self.proposals.insert(c.clone());
            }
            RegisterCall(c) => {
                self.registered.insert(c.clone());
                self.permits.insert(c.clone());
            }
            Issue(c) => {
                self.permits.remove(c);
                self.issued.insert(c.clone());
            }
            DeviceReply(c, o) => {
                self.arrived.insert(c.clone(), o.clone());
            }
            Receive(c, o) => {
                self.confirmed.insert(c.clone(), o.clone());
            }
            AuthorityUpdate => self.policy_rev += 1,
            StoreConnection(up) => self.offline = !*up,
            Restart => {
                self.permits.clear();
                self.intents.clear();
                self.arrived.clear();
                for q in self.queues.values_mut() {
                    q.active = None;
                }
            }
            CancelAck(_) | ReceiptAck(..) | StartWork(_) => (),
            ReviseMessage(a, k, n, text) => {
                self.edits.texts.insert((*a, *k, *n), text.clone());
            }
            RedoFrom(a, cut, _, fresh, _) => {
                let cuts = self.edits.cuts.entry(*a).or_default();
                // New ends increase; intervals with later starts are absorbed.
                cuts.split_off(cut);
                cuts.insert(*cut, *fresh);
            }
        }
        self.length += 1;
    }
    pub fn next_request(&self, a: Actor) -> Option<Request> {
        let q = self.queues.get(&a)?;
        q.tickets.get(q.served).cloned()
    }
}

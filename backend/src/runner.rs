//! Captured generation + Turn + Request travel outside the model's payload.
use crate::{
    PromptKind,
    config::{AppConfig, Model, Provider, ReasoningBudget},
    kernel::*,
    provider_auth::{
        OAuthBinding, ProviderKind, ProviderWire, copilot_transport, resolve_request_auth,
    },
    store::Store,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::VecDeque,
    io::{BufRead, BufReader},
    sync::mpsc,
    time::Duration,
};

#[derive(Debug, Deserialize)]
#[serde(
    tag = "kind",
    content = "text",
    rename_all = "lowercase",
    deny_unknown_fields
)]
pub enum Answer {
    Finish(String),
    Delegate(String),
    Parallel(Vec<String>),
    Note(String),
}
#[derive(Clone)]
pub struct Invocation {
    generation: u64,
    r: Request,
    t: Turn,
}
type Completion = (Invocation, Result<Answer>);

#[derive(Serialize)]
struct ResolvedBody<'a> {
    #[serde(flatten)]
    body: Cow<'a, Body>,
    attachment_text: Vec<String>, // same order as body.attachments
}

fn resolve_body<'a>(s: &Store, body: Cow<'a, Body>) -> Result<ResolvedBody<'a>> {
    let attachment_text = s.attachment_texts(&body)?;
    Ok(ResolvedBody {
        body,
        attachment_text,
    })
}

// Volatile continuation of exactly one captured turn. Once a step succeeds,
// only its successor can be retried. Release carries no model/device payload.
enum Step {
    Start,
    Delegate(Vec<String>),
    Note(Call),
    CheckReceipt(Call),
    Result(Outcome),
    Release,
}

impl Step {
    fn from_answer(r: &Request, answer: Result<Answer>) -> Self {
        match answer {
            Err(e) => Self::Result(Outcome::Failure(format!("{e:#}"))),
            Ok(Answer::Finish(txt)) => Self::Result(Outcome::Success(txt.into())),
            Ok(Answer::Delegate(txt)) => Self::Delegate(vec![txt]),
            Ok(Answer::Parallel(tasks)) => Self::Delegate(tasks),
            Ok(Answer::Note(action)) if !r.children.is_empty() => Self::Note(Call {
                request: r.clone(),
                serial: 0,
                resource: 0,
                action,
            }),
            Ok(Answer::Note(_)) => Self::Result(Outcome::Failure(
                "This task cannot perform the requested model action.".into(),
            )),
        }
    }
}

fn response_text(value: &Value, wire: ProviderWire) -> Result<String> {
    let response_text;
    let text = if matches!(wire, ProviderWire::Messages) {
        response_text = value["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "text")
            .filter_map(|item| item["text"].as_str())
            .collect::<String>();
        (!response_text.is_empty()).then_some(response_text.as_str())
    } else if matches!(wire, ProviderWire::Responses | ProviderWire::CodexEvents) {
        response_text = value["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "message")
            .flat_map(|item| item["content"].as_array().into_iter().flatten())
            .filter(|part| part["type"] == "output_text")
            .filter_map(|part| part["text"].as_str())
            .collect::<String>();
        value["output_text"]
            .as_str()
            .or((!response_text.is_empty()).then_some(response_text.as_str()))
    } else {
        value["choices"][0]["message"]["content"].as_str()
    }
    .context("The model response contains no message text")?;
    Ok(text.to_owned())
}

fn ask_config(
    messages: Value,
    config: &AppConfig,
    oauth: Option<&OAuthBinding>,
    session: Option<&str>,
) -> Result<Answer> {
    let (provider, model) = config
        .main()
        .context("No usable main model is configured")?;
    let (value, wire) = request_model(
        messages,
        provider,
        model,
        oauth,
        session,
        RequestPurpose::Chat,
    )?;
    serde_json::from_str(response_text(&value, wire)?.trim()).context("Invalid model action format")
}

enum RequestPurpose {
    Chat,
    Title(ReasoningBudget),
}

fn request_model(
    messages: Value,
    provider: &Provider,
    model: &Model,
    oauth: Option<&OAuthBinding>,
    session: Option<&str>,
    purpose: RequestPurpose,
) -> Result<(Value, ProviderWire)> {
    let title = matches!(purpose, RequestPurpose::Title(_));
    let wire = provider.model_wire(model);
    let streamed = title && wire == ProviderWire::CodexEvents;
    let open_code = provider.open_code_plan().is_some();
    let request_id = crate::opencode_identity::request_id();
    let extras = model.details.request_extras(open_code)?;
    let resolved = resolve_request_auth(provider, oauth)?;
    let url = provider
        .inference_endpoint(wire, resolved.base_url.as_deref())
        .context("No API endpoint is configured")?;
    let context = crate::header_template::Context {
        session,
        request: &request_id,
        model: &model.model_id,
        provider: &model.provider,
    };
    let user_agent = extras
        .user_agent
        .as_deref()
        .map(|value| crate::header_template::render(&context, value))
        .transpose()?;
    let identity = if open_code {
        crate::opencode_identity::rendered(&context)?
    } else {
        Vec::new()
    };
    let headers = crate::header_template::merged_headers(
        &extras.headers,
        &resolved.headers,
        user_agent.as_deref(),
        &identity,
        &context,
    )?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(if title { 20 } else { 90 })))
        .max_redirects(0)
        .user_agent(ureq::config::AutoHeaderValue::None)
        .build()
        .into();
    let transport = if provider.kind() == ProviderKind::GithubCopilot {
        copilot_transport(&url)
    } else {
        std::borrow::Cow::Borrowed(url.as_str())
    };
    let mut req = agent.post(transport.as_ref());
    if streamed {
        req = req.header("Accept", "text/event-stream");
    }
    if let Some(token) = resolved.token.filter(|v| !v.is_empty()) {
        req = if provider.anthropic() {
            req.header("x-api-key", token)
        } else {
            req.header("Authorization", format!("Bearer {token}"))
        };
    }
    if wire == ProviderWire::Messages {
        req = req.header("anthropic-version", "2023-06-01");
    }
    for (name, value) in headers {
        req = req.header(name, value);
    }
    let mut body = if matches!(wire, ProviderWire::Messages) {
        let (system, turns): (Vec<_>, Vec<_>) = messages
            .as_array()
            .into_iter()
            .flatten()
            .partition(|item| item["role"] == "system");
        let system = system
            .into_iter()
            .filter_map(|item| item["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut body = json!({"model":model.model_id,"messages":turns});
        if !system.is_empty() {
            body["system"] = Value::String(system);
        }
        body
    } else if matches!(wire, ProviderWire::Responses) {
        json!({"model":model.model_id,"input":messages,"stream":false,"store":false})
    } else if streamed {
        json!({"model":model.model_id,"input":[messages[1]],"instructions":messages[0]["content"],"stream":true,"store":false})
    } else if matches!(wire, ProviderWire::CodexEvents) {
        json!({"model":model.model_id,"input":messages,"stream":false,"store":false})
    } else if title {
        json!({"model":model.model_id,"messages":messages,"stream":false})
    } else {
        json!({"model":model.model_id,"messages":messages,"stream":false,"response_format":{"type":"json_object"}})
    };
    crate::model_request::apply_generation_options(&mut body, model, wire);
    if let RequestPurpose::Title(budget) = purpose {
        crate::reasoning::Profile::for_model(provider, model).apply(
            &mut body,
            budget,
            model.max_completion_tokens,
        );
    }
    extras.extend_body(&mut body, &context)?;
    let mut response = req
        .send_json(body)
        .context("Model provider request failed; check the configuration and network connection")?;
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(2 * 1024 * 1024)
        .reader();
    if streamed {
        for line in BufReader::new(&mut reader).lines() {
            let line = line?;
            if let Some(data) = line
                .strip_prefix("data:")
                .filter(|data| data.trim() != "[DONE]")
            {
                let mut event: Value = serde_json::from_str(data)?;
                if event["type"] == "response.completed"
                    && event["response"]["status"] == "completed"
                {
                    return Ok((event["response"].take(), wire));
                }
            }
        }
        anyhow::bail!("Title stream ended without a completed response");
    }
    Ok((serde_json::from_reader(&mut reader)?, wire))
}

pub struct TitleRequest {
    pub(crate) generation: u64,
    pub(crate) core: Actor,
    pub(crate) key: u64,
    pub(crate) text: String,
    pub(crate) system_prompt: String,
    pub(crate) provider: Provider,
    pub(crate) model: Model,
    pub(crate) oauth: Option<OAuthBinding>,
    pub(crate) session: Option<String>,
    pub(crate) budget: ReasoningBudget,
}

pub struct TitleCompletion {
    pub(crate) generation: u64,
    pub(crate) core: Actor,
    pub(crate) key: u64,
    pub(crate) title: Option<String>,
}

impl TitleRequest {
    pub fn discard(&self) -> TitleCompletion {
        TitleCompletion {
            generation: self.generation,
            core: self.core,
            key: self.key,
            title: None,
        }
    }

    pub fn run(self) -> TitleCompletion {
        let messages = json!([
            {"role":"system","content":self.system_prompt},
            {"role":"user","content":self.text},
        ]);
        let title = request_model(
            messages,
            &self.provider,
            &self.model,
            self.oauth.as_ref(),
            self.session.as_deref(),
            RequestPurpose::Title(self.budget),
        )
        .and_then(|(value, wire)| {
            response_text(&value, wire).map(|text| {
                text.trim()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(80)
                    .collect::<String>()
            })
        })
        .ok()
        .filter(|title| !title.is_empty());
        TitleCompletion {
            generation: self.generation,
            core: self.core,
            key: self.key,
            title,
        }
    }
}

pub struct Runner {
    tx: mpsc::Sender<Completion>,
    rx: mpsc::Receiver<Completion>,
    round: VecDeque<Actor>,
    pending: VecDeque<(Invocation, Step)>,
}
impl Default for Runner {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            round: VecDeque::new(),
            pending: VecDeque::new(),
        }
    }
}
impl Runner {
    pub fn pump(&mut self, s: &mut Store) -> Result<()> {
        if !s.foreground {
            return Ok(());
        }
        let g = s.generation;
        while let Ok((i, answer)) = self.rx.try_recv() {
            let step = Step::from_answer(&i.r, answer);
            self.pending.push_back((i, step));
        }
        // Each pending turn gets one attempt per pump, even when a different
        // turn is stuck on an I/O error. Failed continuations stay in the queue.
        let mut error = None;
        for _ in 0..self.pending.len() {
            let (i, step) = self.pending.pop_front().unwrap();
            if let Err(e) = self.drive(s, i, step) {
                error.get_or_insert(e);
            }
        }
        self.schedule(s, g)?;
        error.map_or(Ok(()), Err)
    }

    fn drive(&mut self, s: &mut Store, i: Invocation, mut step: Step) -> Result<()> {
        if i.generation != s.generation || !s.kernel.owns(&i.r, i.t) {
            return Ok(());
        }
        loop {
            if !s.kernel.jobs[&i.r].phase.live() && !matches!(step, Step::CheckReceipt(_)) {
                step = Step::Release;
            }
            match self.advance(s, &i, &step) {
                Ok(Some(next)) => step = next,
                Ok(None) => return Ok(()),
                Err(e) => {
                    if let Step::Note(c) = &step
                        && s.kernel.registered.contains(c)
                    {
                        step = Step::CheckReceipt(c.clone());
                    }
                    self.pending.push_back((i, step));
                    return Err(e);
                }
            }
        }
    }

    fn schedule(&mut self, s: &mut Store, g: u64) -> Result<()> {
        let wakes = s
            .kernel
            .jobs
            .iter()
            .filter_map(|(r, j)| {
                let cause = match &j.phase {
                    Phase::Running
                        if !s.kernel.queues[&j.actor]
                            .active
                            .is_some_and(|t| s.kernel.owns(r, t)) =>
                    {
                        Cause::Interrupted
                    }
                    Phase::Waiting(why) => Cause::Signal(j.wait.as_ref()?.0, why.clone()),
                    _ => return None,
                };
                let e = Event::Wake(
                    r.clone(),
                    j.actor,
                    j.slot,
                    s.kernel.queues[&j.actor].tail(),
                    cause,
                );
                s.kernel.allows(&e, &s.boundary()).then_some(e)
            })
            .next();
        if let Some(e) = wakes {
            s.dispatch(g, e)?;
        }
        // Freeze each finite round: newly arriving Actors cannot extend it indefinitely.
        if self.round.is_empty() {
            self.round.extend(
                s.kernel
                    .queues
                    .iter()
                    .filter(|(_, q)| q.pending())
                    .map(|(a, _)| *a),
            );
        }
        if let Some(a) = self.round.pop_front() {
            if !s.kernel.queues[&a].pending() {
                return Ok(());
            }
            let r = s.kernel.next_request(a).unwrap();
            s.dispatch(g, Event::Tick(a))?;
            let t = s.kernel.queues[&a].active.unwrap();
            return self.drive(
                s,
                Invocation {
                    generation: g,
                    r,
                    t,
                },
                Step::Start,
            );
        }
        Ok(())
    }
    fn advance(&self, s: &mut Store, i: &Invocation, step: &Step) -> Result<Option<Step>> {
        let g = i.generation;
        let r = &i.r;
        let t = i.t;
        match step {
            Step::Start => {
                let j = &s.kernel.jobs[r];
                let children: Vec<_> = s
                    .kernel
                    .jobs
                    .iter()
                    .filter(|(id, _)| id.parent().as_ref() == Some(r))
                    .map(|(id, j)| (id, &j.phase))
                    .collect();
                if children.iter().any(|(_, p)| p.live()) {
                    s.dispatch(g, Event::WaitFor(r.clone(), "child".into(), t))?;
                    return Ok(Some(Step::Release));
                }
                // Recovery consults the call ledger before invoking the model again.
                if let Some(c) = s.kernel.registered.iter().find(|c| &c.request == r) {
                    return Ok(Some(Step::CheckReceipt(c.clone())));
                }
                // Editing.prompt: capture effective inputs on the single writer,
                // before the owned payload crosses the provider boundary.
                let input = resolve_body(s, s.kernel.effective(r, 0, &j.body))?;
                let followups = s
                    .kernel
                    .inputs(r, j)
                    .skip(1)
                    .map(|body| resolve_body(s, body))
                    .collect::<Result<Vec<_>>>()?;
                let root = Request::root(r.core, r.key);
                let root_context = if r.children.is_empty() {
                    None
                } else {
                    let owner = s
                        .kernel
                        .jobs
                        .get(&root)
                        .context("Missing session root request")?;
                    Some(
                        s.kernel
                            .inputs(&root, owner)
                            .map(|body| resolve_body(s, body))
                            .collect::<Result<Vec<_>>>()?,
                    )
                };
                let mut prior_turns = s.kernel.jobs.range(Request::root(r.core, 0)..root)
                    .rev().filter(|(id, _)| id.children.is_empty() && !s.kernel.superseded(id))
                    .take(12).map(|(id, job)| {
                        let followups = s.kernel.inputs(id, job).skip(1).collect::<Vec<_>>();
                        json!({"input":s.kernel.effective(id, 0, &job.body),"followups":followups,"outcome":job.phase})
                    }).collect::<Vec<_>>();
                for turn in s.inherited_context(r.core, 12 - prior_turns.len())? {
                    prior_turns.push(json!({"input":turn.input,"followups":turn.followups,"answers":turn.answers}));
                }
                let kind = PromptKind::conversation(!r.children.is_empty());
                let instruction = s.config.prompts.system_prompt(kind);
                let messages = json!([{"role":"system","content":instruction},
                {"role":"user","content":serde_json::to_string(&json!({"request":input.body,"attachment_text":input.attachment_text,"followups":followups,"root_context":root_context,"child_result":(!children.is_empty()).then_some(children),"prior_turns":prior_turns}))?}]);
                let dest = s
                    .kernel
                    .destination(r)
                    .context("Task has no return destination")?;
                let session = s
                    .config
                    .main()
                    .filter(|(provider, _)| provider.open_code_plan().is_some())
                    .map(|_| s.open_code_inference_session(r.core))
                    .transpose()?;
                s.dispatch(
                    g,
                    Event::Publish(
                        r.clone(),
                        dest,
                        Notice::Progress("Processing task".into()),
                        t,
                    ),
                )?;
                let tx = self.tx.clone();
                let captured = i.clone();
                let config = s.config.clone();
                let oauth = config.main().and_then(|(provider, model)| {
                    s.oauth_binding(&model.provider, provider.kind())
                });
                if let Err(e) =
                    std::thread::Builder::new()
                        .name("dl-model".into())
                        .spawn(move || {
                            let _ = tx.send((
                                captured,
                                ask_config(messages, &config, oauth.as_ref(), session.as_deref()),
                            ));
                        })
                {
                    return Ok(Some(Step::Result(Outcome::Failure(e.to_string()))));
                }
                Ok(None) // pending work now belongs to the model completion channel
            }
            Step::Result(o) => {
                let dest = s
                    .kernel
                    .destination(r)
                    .context("Task has no return destination")?;
                if r.children.is_empty()
                    && let Outcome::Success(b) = o
                    && !s.kernel.jobs[r].answers.contains(b)
                {
                    s.dispatch(g, Event::Reply(r.clone(), b.clone(), t))?;
                }
                s.dispatch(
                    g,
                    Event::Publish(r.clone(), dest, Notice::Result(o.clone()), t),
                )?;
                Ok(Some(Step::Release))
            }
            Step::Delegate(tasks) => {
                if tasks.is_empty() {
                    return Ok(Some(Step::Result(Outcome::Failure(
                        "The model returned no subtasks.".into(),
                    ))));
                }
                let mut key = 0_u64;
                let mut workers = s
                    .kernel
                    .workers
                    .iter()
                    .filter_map(|(w, a)| (*a == r.core).then_some(*w));
                let mut highest = s.kernel.highest;
                let mut events = Vec::new();
                for (idx, txt) in tasks.iter().enumerate() {
                    if idx != 0 {
                        key = key.checked_add(1).context("Child key exhausted")?;
                    }
                    while s.kernel.jobs.contains_key(&r.child(key)) {
                        key = key.checked_add(1).context("Child key exhausted")?;
                    }
                    let w = if let Some(w) = workers.next() {
                        w
                    } else {
                        highest = highest.checked_add(1).context("Actor ID exhausted")?;
                        events.push(Event::Spawn(r.core, highest));
                        highest
                    };
                    let mut b = s.kernel.jobs[r].body.clone();
                    b.text.clone_from(txt);
                    events.push(Event::Delegate(r.clone(), r.child(key), w, b, t));
                }
                events.push(Event::WaitFor(r.clone(), "child".into(), t));
                s.dispatch_batch(g, events)?;
                Ok(Some(Step::Release))
            }
            Step::Note(c) => {
                if let Some(old) = s.kernel.registered.iter().find(|old| &old.request == r) {
                    return Ok(Some(Step::CheckReceipt(old.clone())));
                }
                if !s.kernel.proposals.contains(c) {
                    s.dispatch(g, Event::Propose(c.clone(), t))?;
                }
                if !s.boundary().authorized(s.kernel.policy_rev, c) {
                    return Ok(Some(Step::Result(Outcome::Failure(
                        "Note device is not authorized.".into(),
                    ))));
                }
                s.record_note(g, c)?;
                Ok(Some(Step::CheckReceipt(c.clone())))
            }
            Step::CheckReceipt(c) => {
                if let Some(o) = s.reconcile_call(g, c)? {
                    return Ok(Some(Step::Result(o)));
                }
                if s.kernel.jobs[r].phase.live() {
                    s.dispatch(g, Event::WaitFor(r.clone(), "device".into(), t))?;
                }
                Ok(Some(Step::Release))
            }
            Step::Release => {
                s.dispatch(g, Event::EndTurn(t))?;
                Ok(None)
            }
        }
    }
}

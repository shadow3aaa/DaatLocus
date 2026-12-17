//! Translation of DL.Runtime.ProviderProbe. Provider framing is external;
//! protocol evidence determines the result; response previews are inert text.
use crate::{
    Model, Provider,
    provider_auth::{OAuthBinding, ProviderWire, copilot_transport, resolve_probe_auth},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{io::Read, sync::Arc, time::Duration};

const TOOL: &str = "dl_connection_probe";
const LIMIT: u64 = 256 * 1024;
const BODY_PREVIEW_LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeCheck {
    Plain,
    Stream,
    Tool,
}

impl ProbeCheck {
    pub const ALL: [Self; 3] = [Self::Plain, Self::Stream, Self::Tool];
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeStatus {
    Passed(ProbeResponse),
    Failed {
        reason: String,
        response: Option<ProbeResponse>,
    },
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeResponse {
    pub status: u16,
    pub body: Arc<str>,
    pub truncated: bool,
}

/// An owned snapshot of the draft and its eligible saved credential reference.
pub struct ProviderProbe {
    provider: Provider,
    oauth: Option<OAuthBinding>,
    model: Model,
    session: Option<String>,
}

impl ProviderProbe {
    pub(crate) fn new(
        provider: Provider,
        oauth: Option<OAuthBinding>,
        model: Model,
        session: Option<String>,
    ) -> Self {
        Self {
            provider,
            oauth,
            model,
            session,
        }
    }

    /// Run the checks without saving anything. A false return from the
    /// observer cancels subsequent requests; the current request is bounded.
    pub fn run(self, publish: impl FnMut(ProbeCheck, ProbeStatus) -> bool) {
        run(
            &self.provider,
            self.oauth.as_ref(),
            &self.model,
            self.session.as_deref(),
            publish,
        );
    }
}

fn run(
    provider: &Provider,
    oauth: Option<&OAuthBinding>,
    model: &Model,
    session: Option<&str>,
    mut publish: impl FnMut(ProbeCheck, ProbeStatus) -> bool,
) {
    let codex = matches!(provider, Provider::Codex { api_key: None, .. });
    let copilot = matches!(provider, Provider::GithubCopilot { .. });
    let open_code = provider.open_code_plan().is_some();
    let wire = provider.model_wire(model);
    let extras = model.details.request_extras(open_code);
    let model_id = &model.model_id;
    let provider_key = provider.token();
    let configured = provider.base_url();
    let parsed_url = url::Url::parse(configured.trim()).ok();
    let mut secrets = model
        .details
        .headers
        .values()
        .map(String::as_str)
        .collect::<Vec<_>>();
    secrets.extend(provider_key.as_deref());
    if let Some(url) = &parsed_url {
        secrets.extend(url.password());
        secrets.extend(url.query());
    }
    let query_values: Vec<_> = parsed_url
        .iter()
        .flat_map(|url| url.query_pairs())
        .map(|(_, value)| value)
        .collect();
    secrets.extend(query_values.iter().map(|value| value.as_ref()));
    let mut auth = None;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(12)))
        .max_redirects(0)
        .user_agent(ureq::config::AutoHeaderValue::None)
        .http_status_as_error(false)
        .build()
        .into();
    for check in ProbeCheck::ALL {
        let status = if codex && check == ProbeCheck::Plain {
            ProbeStatus::Unsupported
        } else {
            let mut detail = None;
            let mut request_secrets = secrets.clone();
            let result = (|| -> Result<ProbeResponse> {
                ensure!(!model_id.trim().is_empty(), "No model ID is configured");
                let extras = extras.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
                let auth = auth
                    .get_or_insert_with(|| {
                        let auth = resolve_probe_auth(provider, oauth)?;
                        Ok::<_, anyhow::Error>(auth)
                    })
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("Authorization: {e:#}"))?;
                let streamed = codex || check == ProbeCheck::Stream;
                let endpoint = provider
                    .inference_endpoint(wire, auth.base_url.as_deref(), model_id, streamed)
                    .context("No API endpoint is configured")?;
                let transport = if copilot {
                    copilot_transport(&endpoint)
                } else {
                    std::borrow::Cow::Borrowed(endpoint.as_str())
                };
                let mut req = agent.post(transport.as_ref());
                if let Some((name, value)) = crate::provider_auth::inference_auth_header(
                    provider.kind(),
                    auth.token.as_deref(),
                ) {
                    req = req.header(name, value);
                }
                if wire == ProviderWire::Messages {
                    req = req.header("anthropic-version", "2023-06-01");
                }
                if streamed {
                    req = req.header("Accept", "text/event-stream");
                }
                let request_id = crate::opencode_identity::request_id();
                let context = crate::header_template::Context {
                    session,
                    request: &request_id,
                    model: model_id,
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
                    &auth.headers,
                    user_agent.as_deref(),
                    &identity,
                    &context,
                )?;
                for (name, value) in headers {
                    req = req.header(name, value);
                }
                let mut body = payload(wire, model_id, check, streamed);
                crate::model_request::apply_generation_options(&mut body, model, wire);
                extras.extend_body(&mut body, &context)?;
                // Used only within this request and its sanitized report.
                let mut response = req.send_json(body)?;
                let status = response.status();
                let mut bytes = Vec::new();
                let read = response
                    .body_mut()
                    .as_reader()
                    .take(LIMIT + 1)
                    .read_to_end(&mut bytes);
                let over_limit = bytes.len() as u64 > LIMIT;
                let body = String::from_utf8_lossy(&bytes);
                let mut response_secrets = request_secrets.clone();
                response_secrets.extend(auth.token.as_deref());
                response_secrets.extend(auth.headers.iter().filter_map(|(name, value)| {
                    (name == crate::provider_auth::CODEX_ACCOUNT_HEADER).then_some(value.as_str())
                }));
                let response = response_detail(
                    status.as_u16(),
                    &body,
                    read.is_err() || over_limit,
                    &response_secrets,
                );
                detail = Some(response.clone());
                ensure!(status.is_success(), "HTTP {status}");
                read?;
                ensure!(!over_limit, "Response exceeded the {LIMIT}-byte limit");
                let body = std::str::from_utf8(&bytes)?;
                let evidence = if streamed {
                    sse(wire, body)?
                } else {
                    let value = serde_json::from_str(body)?;
                    provider_error(&value)?;
                    json_evidence(wire, &value)
                };
                require_evidence(check, streamed, evidence)?;
                Ok(response)
            })();
            match result {
                Ok(response) => ProbeStatus::Passed(response),
                Err(error) => {
                    if let Some(Ok(auth)) = auth.as_ref() {
                        request_secrets.extend(auth.token.as_deref());
                        request_secrets.extend(auth.headers.iter().filter_map(|(name, value)| {
                            (name == crate::provider_auth::CODEX_ACCOUNT_HEADER)
                                .then_some(value.as_str())
                        }));
                    }
                    ProbeStatus::Failed {
                        reason: diagnostic_preview(&format!("{error:#}"), &request_secrets),
                        response: detail,
                    }
                }
            }
        };
        if !publish(check, status) {
            break;
        }
    }
}

fn response_detail(status: u16, raw: &str, incomplete: bool, secrets: &[&str]) -> ProbeResponse {
    let escaped: Vec<_> = secrets
        .iter()
        .map(|secret| serde_json::Value::String((*secret).into()).to_string())
        .collect();
    let patterns: Vec<_> = secrets
        .iter()
        .copied()
        .chain(
            escaped
                .iter()
                .filter_map(|value| value.strip_prefix('"')?.strip_suffix('"')),
        )
        .collect();
    let sanitized = redact_secrets(raw.to_owned(), &patterns)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut chars = sanitized
        .chars()
        .filter(|c| matches!(c, '\n' | '\t') || safe_diagnostic_char(*c));
    let body = chars
        .by_ref()
        .take(BODY_PREVIEW_LIMIT)
        .collect::<String>()
        .into();
    ProbeResponse {
        status,
        body,
        truncated: incomplete || chars.next().is_some(),
    }
}

pub(crate) fn http_error(response: &mut ureq::http::Response<ureq::Body>) -> anyhow::Error {
    let status = response.status();
    let mut bytes = Vec::new();
    let read = response
        .body_mut()
        .as_reader()
        .take(LIMIT)
        .read_to_end(&mut bytes);
    let raw = String::from_utf8_lossy(&bytes);
    let raw = raw.trim();
    if raw.is_empty() {
        match read {
            Ok(_) => anyhow::anyhow!("HTTP {status}"),
            Err(error) => anyhow::anyhow!("HTTP {status}: {error}"),
        }
    } else {
        let value = serde_json::from_str::<Value>(raw).ok();
        let detail = value.as_ref().and_then(error_message).unwrap_or(raw);
        anyhow::anyhow!("HTTP {status}: {detail}")
    }
}

fn error_message(value: &Value) -> Option<&str> {
    [
        &value["error"]["message"],
        &value["error"],
        &value["message"],
    ]
    .into_iter()
    .find_map(|v| v.as_str().filter(|s| !s.trim().is_empty()))
}

fn provider_error(value: &Value) -> Result<()> {
    let kind = value["type"].as_str();
    if !value["error"].is_null()
        || matches!(
            kind,
            Some("error" | "response.failed" | "response.incomplete")
        )
    {
        if let Some(detail) = error_message(value).or_else(|| error_message(&value["response"])) {
            bail!("{detail}");
        }
        bail!("{value}");
    }
    Ok(())
}

pub(crate) fn redact_secrets(mut text: String, secrets: &[&str]) -> String {
    let mut secrets = secrets
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    secrets.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
    secrets.dedup();
    for secret in secrets {
        text = text.replace(secret, "[redacted]");
    }
    text
}

fn safe_diagnostic_char(c: char) -> bool {
    !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn diagnostic_preview(raw: &str, secrets: &[&str]) -> String {
    let detail = redact_secrets(raw.to_owned(), secrets);
    let mut chars = detail
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| safe_diagnostic_char(*c))
        .collect::<String>();
    if let Some((end, _)) = chars.char_indices().nth(279)
        && chars[end..].len() > chars[end..].chars().next().map_or(0, char::len_utf8)
    {
        chars.truncate(end);
        chars.push('…');
    }
    chars
}

fn require_evidence(check: ProbeCheck, streamed: bool, evidence: Evidence) -> Result<()> {
    if !evidence.terminal {
        bail!(if streamed {
            "Stream ended without a completion event"
        } else {
            "Response did not report completion"
        });
    }
    if check == ProbeCheck::Tool {
        ensure!(
            evidence.tool,
            "Response did not contain the requested tool call"
        );
    } else {
        ensure!(evidence.text, "Response did not contain any text");
    }
    Ok(())
}

fn payload(wire: ProviderWire, model: &str, check: ProbeCheck, stream: bool) -> Value {
    use ProviderWire::*;
    let tool = check == ProbeCheck::Tool;
    let prompt = if tool {
        "Call dl_connection_probe with an empty object."
    } else {
        "Reply with OK."
    };
    let messages = json!([{"role":"user", "content":prompt}]);
    let schema = json!({"type":"object", "properties":{}, "additionalProperties":false});
    let mut body = match wire {
        ChatCompletions => {
            json!({"model":model,"messages":messages,"stream":stream})
        }
        Messages => json!({"model":model,"messages":messages,"stream":stream}),
        Responses => {
            json!({"model":model,"input":messages,"stream":stream,"store":false})
        }
        CodexEvents => {
            json!({"model":model,"input":messages,"stream":true,"store":false,"instructions":"Connection diagnostic."})
        }
        Gemini => json!({
            "contents":[{"role":"user","parts":[{"text":prompt}]}]
        }),
    };
    if tool {
        match wire {
            Gemini => {
                body["tools"] = json!([{"functionDeclarations":[{
                    "name": TOOL,
                    "description": "Inert connectivity check",
                    "parameters": crate::agent_tool::gemini_schema(&schema),
                }]}]);
                body["toolConfig"] = json!({
                    "functionCallingConfig": {
                        "mode": "ANY",
                        "allowedFunctionNames": [TOOL],
                    }
                });
            }
            _ => {
                let (tools, choice) = match wire {
                    ChatCompletions => (
                        json!([{"type":"function","function":{"name":TOOL,"description":"Inert connectivity check","parameters":schema}}]),
                        json!({"type":"function","function":{"name":TOOL}}),
                    ),
                    Messages => (
                        json!([{"name":TOOL,"description":"Inert connectivity check","input_schema":schema}]),
                        json!({"type":"tool","name":TOOL}),
                    ),
                    Responses | CodexEvents => (
                        json!([{"type":"function","name":TOOL,"description":"Inert connectivity check","parameters":schema}]),
                        json!({"type":"function","name":TOOL}),
                    ),
                    Gemini => unreachable!(),
                };
                body["tools"] = tools;
                body["tool_choice"] = choice;
            }
        }
    }
    body
}

#[derive(Default)]
struct Evidence {
    terminal: bool,
    text: bool,
    tool: bool,
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}
fn text(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

fn json_evidence(wire: ProviderWire, v: &Value) -> Evidence {
    use ProviderWire::*;
    if !v["error"].is_null() {
        return Evidence::default();
    }
    match wire {
        ChatCompletions => {
            let choice = &v["choices"][0];
            let msg = &choice["message"];
            Evidence {
                terminal: matches!(
                    choice["finish_reason"].as_str(),
                    Some("stop" | "tool_calls" | "length")
                ),
                text: text(&msg["content"]),
                tool: choice["finish_reason"] == "tool_calls"
                    && items(&msg["tool_calls"])
                        .any(|c| c["type"] == "function" && c["function"]["name"] == TOOL),
            }
        }
        Messages => Evidence {
            terminal: v["type"] == "message"
                && matches!(
                    v["stop_reason"].as_str(),
                    Some("end_turn" | "stop_sequence" | "max_tokens" | "tool_use")
                ),
            text: items(&v["content"]).any(|block| block["type"] == "text" && text(&block["text"])),
            tool: v["stop_reason"] == "tool_use"
                && items(&v["content"])
                    .any(|block| block["type"] == "tool_use" && block["name"] == TOOL),
        },
        Responses | CodexEvents => Evidence {
            terminal: v["status"] == "completed",
            text: items(&v["output"])
                .flat_map(|item| items(&item["content"]))
                .any(|part| part["type"] == "output_text" && text(&part["text"])),
            tool: items(&v["output"])
                .any(|item| item["type"] == "function_call" && item["name"] == TOOL),
        },
        Gemini => {
            let candidate = &v["candidates"][0];
            let parts = candidate["content"]["parts"].as_array();
            Evidence {
                terminal: matches!(
                    candidate["finishReason"].as_str(),
                    Some("STOP" | "MAX_TOKENS")
                ),
                text: parts
                    .into_iter()
                    .flatten()
                    .any(|part| part["thought"].as_bool() != Some(true) && text(&part["text"])),
                tool: parts
                    .into_iter()
                    .flatten()
                    .any(|part| part["functionCall"]["name"] == TOOL),
            }
        }
    }
}

fn sse(wire: ProviderWire, body: &str) -> Result<Evidence> {
    use ProviderWire::*;
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        provider_error(&value)?;
        bail!("Expected an event stream but received JSON");
    }
    let body = body.replace("\r\n", "\n");
    let mut e = Evidence::default();
    let mut finished = false;
    // SSE records are delivered only after the terminating empty line.
    for (record, _) in body.match_indices("\n\n").scan(0, |start, (end, m)| {
        let record = &body[*start..end];
        *start = end + m.len();
        Some((record, m))
    }) {
        let data = record
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|s| s.strip_prefix(' ').unwrap_or(s))
            .collect::<Vec<_>>()
            .join("\n");
        if data.is_empty() {
            continue;
        }
        if wire != Gemini {
            ensure!(
                !e.terminal,
                "Stream contained data after the completion event"
            );
        }
        if wire == ChatCompletions && data == "[DONE]" {
            e.terminal = finished;
            continue;
        }
        let v: Value = serde_json::from_str(&data).context("Invalid event stream data")?;
        ensure!(v.is_object(), "Event stream data is not a JSON object");
        provider_error(&v)?;
        let event = v["type"].as_str().unwrap_or_default();
        match wire {
            ChatCompletions => {
                let c = &v["choices"][0];
                e.text |= text(&c["delta"]["content"]);
                finished |= matches!(c["finish_reason"].as_str(), Some("stop" | "length"));
            }
            Messages => match event {
                "message_stop" => e.terminal = finished,
                "message_delta" => {
                    finished = matches!(
                        v["delta"]["stop_reason"].as_str(),
                        Some("end_turn" | "stop_sequence" | "max_tokens")
                    )
                }
                "content_block_delta" if v["delta"]["type"] == "text_delta" => {
                    e.text |= text(&v["delta"]["text"])
                }
                _ => {}
            },
            Responses | CodexEvents => match event {
                "response.completed" => e = json_evidence(wire, &v["response"]),
                _ => {}
            },
            Gemini => {
                for candidate in items(&v["candidates"]) {
                    for part in items(&candidate["content"]["parts"]) {
                        e.text |= part["thought"].as_bool() != Some(true) && text(&part["text"]);
                        e.tool |= part["functionCall"]["name"] == TOOL;
                    }
                    finished |= matches!(
                        candidate["finishReason"].as_str(),
                        Some("STOP" | "MAX_TOKENS")
                    );
                }
            }
        }
    }
    if wire == Gemini {
        e.terminal = finished;
    }
    Ok(e)
}

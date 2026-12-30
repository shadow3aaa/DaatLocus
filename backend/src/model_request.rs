//! Translation of ProviderModels.extensionsAllowed, renderBodyString and extend.
use crate::{Model, ModelDetails, header_template, provider_auth::ProviderWire};
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn apply_generation_options(body: &mut Value, model: &Model, wire: ProviderWire) {
    use ProviderWire::*;
    if let Some(temperature) = model.temperature {
        if wire == Gemini {
            body["generationConfig"]["temperature"] = Value::from(temperature);
        } else {
            body["temperature"] = Value::from(temperature);
        }
    }
    let field = match wire {
        ChatCompletions => "max_completion_tokens",
        Messages => "max_tokens",
        Responses => "max_output_tokens",
        CodexEvents => return,
        Gemini => "generationConfig.maxOutputTokens",
    };
    if let Some(limit) = model.max_completion_tokens.filter(|&n| n > 0) {
        if wire == Gemini {
            body["generationConfig"]["maxOutputTokens"] = Value::from(limit);
        } else {
            body[field] = Value::from(limit);
        }
    }
}

const HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
    "cookie",
    "host",
    "connection",
    "proxy-connection",
    "content-type",
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "expect",
    "trailer",
    "upgrade",
    "te",
    "accept",
    "anthropic-version",
    crate::provider_auth::CODEX_ACCOUNT_HEADER,
    crate::http_port::FORWARDED_USER_AGENT_HEADER,
];
const BODY: &[&str] = &[
    "model",
    "messages",
    "input",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "functions",
    "function_call",
    "response_format",
    "store",
    "temperature",
    "max_completion_tokens",
    "max_output_tokens",
    "max_tokens",
    "instructions",
    "system",
    "previous_response_id",
    "conversation",
    "contents",
    "systemInstruction",
    "generationConfig",
    "toolConfig",
];

pub(crate) struct RequestExtras {
    pub headers: Vec<(String, String)>,
    pub user_agent: Option<String>,
    body: Map<String, Value>,
}

impl RequestExtras {
    pub fn extend_body(
        &self,
        request: &mut Value,
        context: &header_template::Context<'_>,
    ) -> Result<()> {
        if let Some(fields) = request.as_object_mut() {
            let mut extras = self.body.clone();
            for value in extras.values_mut() {
                visit_body_strings(value, &mut |value| {
                    if !header_template::placeholder_free(value) {
                        *value = header_template::expand(context, value)?;
                    }
                    Ok(())
                })?;
            }
            for (name, value) in extras {
                fields.entry(name).or_insert(value);
            }
        }
        Ok(())
    }
}

impl ModelDetails {
    pub fn parse_user_agent(source: &str) -> Result<Option<String>> {
        ensure!(
            source.bytes().all(|b| b == b' ' || b.is_ascii_graphic()),
            "User-Agent must contain only printable ASCII characters"
        );
        let value = source.trim();
        Ok((!value.is_empty()).then(|| value.to_owned()))
    }

    pub fn parse_headers(source: &str) -> Result<BTreeMap<String, String>> {
        Self::parse_headers_for(false, source)
    }

    pub fn parse_headers_for(open_code: bool, source: &str) -> Result<BTreeMap<String, String>> {
        let headers = if source.trim().is_empty() {
            BTreeMap::new()
        } else {
            serde_json::from_str(source)
                .context("custom headers must be a JSON object of strings")?
        };
        validate_headers(&headers)?;
        for value in headers.values() {
            header_template::validate(open_code, value)?;
        }
        Ok(headers)
    }

    pub fn parse_user_agent_template(open_code: bool, source: &str) -> Result<Option<String>> {
        let value = Self::parse_user_agent(source)?;
        if let Some(value) = &value {
            header_template::validate(open_code, value)?;
        }
        Ok(value)
    }

    pub fn parse_body(source: &str) -> Result<Option<String>> {
        Self::parse_body_for(false, source)
    }

    pub fn parse_body_for(open_code: bool, source: &str) -> Result<Option<String>> {
        let body = validate_body(open_code, source)?;
        Ok((!body.is_empty()).then(|| source.trim().to_owned()))
    }

    pub(crate) fn request_extras(&self, open_code: bool) -> Result<RequestExtras> {
        let body = validate_body(open_code, self.body_json.as_deref().unwrap_or_default())?;
        if open_code {
            // OpenCode's identity preset owns the transport headers. The model's
            // stored User-Agent and custom headers are not part of the request.
            return Ok(RequestExtras {
                headers: Vec::new(),
                user_agent: None,
                body,
            });
        }
        let mut headers = validate_headers(&self.headers)?;
        for value in self.headers.values() {
            header_template::validate(false, value)?;
        }
        let mut legacy = None;
        headers.retain(|(name, value)| {
            if name == "user-agent" {
                legacy = Some(value.clone());
                false
            } else {
                true
            }
        });
        let explicit = Self::parse_user_agent(self.user_agent.as_deref().unwrap_or_default())?;
        let user_agent = match (explicit, legacy) {
            (Some(agent), _) => Some(agent),
            (None, Some(value)) => Self::parse_user_agent(&value)?,
            (None, None) => None,
        };
        if let Some(agent) = &user_agent {
            header_template::validate(false, agent)?;
        }
        Ok(RequestExtras {
            headers,
            user_agent,
            body,
        })
    }
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_visible_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
}

fn validate_headers(source: &BTreeMap<String, String>) -> Result<Vec<(String, String)>> {
    let mut seen = BTreeSet::new();
    let mut headers = Vec::with_capacity(source.len());
    for (name, value) in source {
        ensure!(
            !name.is_empty() && name.bytes().all(is_tchar),
            "invalid custom header name"
        );
        let lower = name.to_ascii_lowercase();
        ensure!(!HEADERS.contains(&lower.as_str()), "reserved custom header");
        ensure!(
            is_visible_header_value(value),
            "invalid custom header value"
        );
        if lower == "user-agent" {
            ModelDetails::parse_user_agent(value)?;
        }
        ensure!(seen.insert(lower.clone()), "duplicate custom header name");
        headers.push((lower, value.clone()));
    }
    Ok(headers)
}

fn visit_body_strings(
    value: &mut Value,
    visit: &mut impl FnMut(&mut String) -> Result<()>,
) -> Result<()> {
    match value {
        Value::String(text) => visit(text),
        Value::Array(items) => items
            .iter_mut()
            .try_for_each(|value| visit_body_strings(value, visit)),
        Value::Object(fields) => fields
            .values_mut()
            .try_for_each(|value| visit_body_strings(value, visit)),
        _ => Ok(()),
    }
}

fn validate_body(open_code: bool, source: &str) -> Result<Map<String, Value>> {
    if source.trim().is_empty() {
        return Ok(Map::new());
    }
    let mut body: Map<String, Value> =
        serde_json::from_str(source).context("custom body must be a JSON object")?;
    ensure!(
        !body.keys().any(|name| BODY.contains(&name.as_str())),
        "reserved custom body field"
    );
    for value in body.values_mut() {
        visit_body_strings(value, &mut |value| {
            header_template::validate(open_code, value)
        })?;
    }
    Ok(body)
}

//! Translation of `DL.HeaderTemplate`: bounded, non-recursive request-header
//! templates. Only explicit request metadata can be substituted; message text,
//! titles, attachments and the environment are not template inputs.
use anyhow::{Context as _, Result, ensure};
use ureq::http::HeaderMap;

pub const SESSION: &str = "{{session}}";
pub(crate) const REQUEST: &str = "{{request}}";
pub(crate) const MODEL: &str = "{{model}}";
pub(crate) const PROVIDER: &str = "{{provider}}";
pub(crate) const MAX_LENGTH: usize = 4096;

pub const TOKENS: [&str; 4] = [SESSION, REQUEST, MODEL, PROVIDER];

/// Values available when one HTTP request is constructed.
pub(crate) struct Context<'a> {
    pub session: Option<&'a str>,
    pub request: &'a str,
    pub model: &'a str,
    pub provider: &'a str,
}

pub(crate) fn placeholder_free(value: &str) -> bool {
    !value.contains("{{") && !value.contains("}}")
}

pub(crate) fn uses_session(value: &str) -> bool {
    value.contains(SESSION)
}

/// The template is well-formed when every token is known and every brace pair
/// belongs to one. Unknown or malformed tokens are rejected.
pub(crate) fn valid(value: &str) -> bool {
    let mut residual = value.to_owned();
    for token in TOKENS {
        residual = residual.replace(token, "");
    }
    !residual.contains("{{") && !residual.contains("}}")
}

pub(crate) fn validate(open_code: bool, value: &str) -> Result<()> {
    ensure!(
        valid(value),
        "request template contains an unknown or malformed variable"
    );
    ensure!(
        open_code || !uses_session(value),
        "request template variable \"session\" is unavailable for this provider"
    );
    Ok(())
}

/// Substitution is fixed-order and non-recursive. Context values may not contain
/// tokens, so a replacement cannot introduce a new one.
pub(crate) fn render(context: &Context<'_>, value: &str) -> Result<String> {
    let rendered = expand(context, value)?;
    ensure!(
        rendered.len() <= MAX_LENGTH,
        "header template result is too long"
    );
    ensure!(
        !rendered.contains(['\r', '\n']),
        "header template result contains a line break"
    );
    Ok(rendered)
}

pub(crate) fn expand(context: &Context<'_>, value: &str) -> Result<String> {
    ensure!(
        valid(value),
        "request template contains an unknown or malformed variable"
    );
    let session = context.session.unwrap_or_default();
    ensure!(
        !uses_session(value) || context.session.is_some(),
        "request template variable \"session\" is unavailable"
    );
    ensure!(
        [session, context.request, context.model, context.provider]
            .iter()
            .all(|value| placeholder_free(value)),
        "request template context is invalid"
    );
    Ok(value
        .replace(SESSION, session)
        .replace(REQUEST, context.request)
        .replace(MODEL, context.model)
        .replace(PROVIDER, context.provider))
}

/// Merge order: model extras, then authentication, then the inference User-Agent,
/// then the provider identity. Later entries replace earlier entries by name.
pub(crate) fn merged_headers(
    extras: &HeaderMap,
    auth: &[(String, String)],
    user_agent: Option<&str>,
    identity: &[(String, String)],
    context: &Context<'_>,
) -> Result<Vec<(String, String)>> {
    let mut merged = Vec::new();
    for (name, value) in extras {
        merged.push((
            name.as_str().to_owned(),
            render(
                context,
                value.to_str().context("invalid custom header value")?,
            )?,
        ));
    }
    overlay(&mut merged, auth);
    if let Some(agent) = user_agent {
        overlay(&mut merged, &[("user-agent".to_owned(), agent.to_owned())]);
    }
    overlay(&mut merged, identity);
    Ok(merged)
}

fn overlay(base: &mut Vec<(String, String)>, entries: &[(String, String)]) {
    for (name, value) in entries {
        base.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        base.push((name.clone(), value.clone()));
    }
}

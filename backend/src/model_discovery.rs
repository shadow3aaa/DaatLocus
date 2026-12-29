//! Translation of DL.Runtime.ModelDiscovery, including its HTTP platform boundary.
use crate::{
    ModelApi, Provider,
    http_port::{self, HttpError, HttpErrorKind, HttpRequest, RedirectPolicy},
    provider_auth::{
        AuthHttpStatusError, OAuthBinding, copilot_transport, resolve_probe_auth_async,
    },
    time_port::Duration,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::OnceLock,
};

const PAGE_LIMIT: usize = 8;
const MODEL_LIMIT: usize = 4096;
const BYTE_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum ModelCapability {
    TextInput = 0,
    ImageInput = 1,
    AudioInput = 2,
    VideoInput = 3,
    TextOutput = 4,
    ImageOutput = 5,
    AudioOutput = 6,
    Embeddings = 7,
    Tools = 8,
    Reasoning = 9,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub name: Option<String>,
    pub family: Option<String>,
    pub capabilities: Vec<ModelCapability>,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<usize>,
    pub opencode_preset: Option<ModelApi>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    OpenAi,
    Anthropic,
    Codex,
    Gemini,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogStage {
    Authorization,
    Catalog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogTransport {
    Timeout,
    HostNotFound,
    Refused,
    Disconnected,
    Tls,
    Redirect,
    InvalidHttp,
    Other,
}

/// Diagnostic data safe to show without exposing request URLs, credentials or response bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogError {
    MissingEndpoint,
    InvalidEndpoint,
    MissingCodexLogin,
    MissingCopilotToken,
    UnusableCodexCredential,
    InvalidCopilotTokenResponse,
    Http(CatalogStage, u16),
    Transport(CatalogStage, CatalogTransport),
    BodyTooLarge,
    InvalidJson,
    MissingModelList(&'static str),
    MissingCursor,
    RepeatedCursor,
}

fn transport_error(stage: CatalogStage, error: &HttpError) -> CatalogError {
    use CatalogTransport::*;
    if error.kind == HttpErrorKind::BodyTooLarge && stage == CatalogStage::Catalog {
        return CatalogError::BodyTooLarge;
    }
    let lower = error.message.to_ascii_lowercase();
    let cause = match error.kind {
        HttpErrorKind::ConnectTimeout
        | HttpErrorKind::SendTimeout
        | HttpErrorKind::RecvResponseTimeout
        | HttpErrorKind::ReadTimeout
        | HttpErrorKind::GlobalTimeout => Timeout,
        HttpErrorKind::RedirectBlocked => Redirect,
        HttpErrorKind::InvalidRequest => InvalidHttp,
        HttpErrorKind::ConnectionFailed
        | HttpErrorKind::CorsOrNetworkBlocked
        | HttpErrorKind::Other => {
            if lower.contains("refused") {
                Refused
            } else if lower.contains("dns")
                || lower.contains("host not found")
                || lower.contains("failed to lookup")
                || lower.contains("name or service not known")
            {
                HostNotFound
            } else if lower.contains("tls")
                || lower.contains("rustls")
                || lower.contains("ssl")
                || lower.contains("certificate")
            {
                Tls
            } else if lower.contains("reset")
                || lower.contains("aborted")
                || lower.contains("eof")
                || lower.contains("broken pipe")
                || lower.contains("disconnected")
            {
                Disconnected
            } else {
                Other
            }
        }
        HttpErrorKind::BodyTooLarge | HttpErrorKind::Cancelled => Other,
    };
    CatalogError::Transport(stage, cause)
}

async fn catalog_auth(
    provider: &Provider,
    oauth: Option<&OAuthBinding>,
) -> Result<crate::ResolvedAuth, CatalogError> {
    match provider {
        Provider::Codex { api_key: None, .. } => {
            if oauth.is_none() {
                return Err(CatalogError::MissingCodexLogin);
            }
            resolve_probe_auth_async(provider, oauth)
                .await
                .map_err(|_| CatalogError::UnusableCodexCredential)
        }
        Provider::GithubCopilot {
            github_token,
            auth_file,
        } => {
            if oauth.is_none() && (github_token.trim().is_empty() || !auth_file.is_empty()) {
                return Err(CatalogError::MissingCopilotToken);
            }
            resolve_probe_auth_async(provider, oauth)
                .await
                .map_err(|e| {
                    if let Some(status) = e.downcast_ref::<AuthHttpStatusError>() {
                        CatalogError::Http(CatalogStage::Authorization, status.0)
                    } else if let Some(http_err) = e.downcast_ref::<HttpError>() {
                        transport_error(CatalogStage::Authorization, http_err)
                    } else {
                        CatalogError::InvalidCopilotTokenResponse
                    }
                })
        }
        _ => Ok(resolve_probe_auth_async(provider, oauth)
            .await
            .map_err(|_| CatalogError::InvalidEndpoint)?),
    }
}

/// A read-only catalog request. Execute after releasing the backend lock.
pub struct ModelDiscovery(Provider, Option<OAuthBinding>);

impl ModelDiscovery {
    pub(crate) fn new(provider: Provider, oauth: Option<OAuthBinding>) -> Self {
        Self(provider, oauth)
    }

    pub fn run(self) -> Result<Vec<DiscoveredModel>, CatalogError> {
        #[cfg(not(target_family = "wasm"))]
        {
            crate::spawn_port::block_on_native(self.run_async())
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = self;
            Err(CatalogError::Transport(
                CatalogStage::Catalog,
                CatalogTransport::Other,
            ))
        }
    }

    pub async fn run_async(self) -> Result<Vec<DiscoveredModel>, CatalogError> {
        let provider = self.0;
        let configured = provider.base_url();
        let base = configured.trim().trim_end_matches('/');
        let (url, format, anonymous) = match &provider {
            Provider::OpenCodeZen { .. } => (
                "https://opencode.ai/inference/v1/models".into(),
                Format::OpenAi,
                true,
            ),
            Provider::OpenCodeGo { .. } => (
                "https://opencode.ai/inference/go/v1/models".into(),
                Format::OpenAi,
                true,
            ),
            Provider::Codex { api_key: None, .. } => (
                "https://chatgpt.com/backend-api/codex/models?client_version=0.162.0".into(),
                Format::Codex,
                false,
            ),
            Provider::AnthropicCompatible { .. } => {
                if base.is_empty() {
                    return Err(CatalogError::MissingEndpoint);
                }
                (
                    format!("{}/v1/models", base.strip_suffix("/v1").unwrap_or(base)),
                    Format::Anthropic,
                    false,
                )
            }
            Provider::GeminiCompatible { .. } => {
                let target = crate::provider_auth::gemini_base(base);
                if target.is_empty() {
                    return Err(CatalogError::MissingEndpoint);
                }
                (format!("{target}/models"), Format::Gemini, false)
            }
            _ => {
                if base.is_empty() {
                    return Err(CatalogError::MissingEndpoint);
                }
                (format!("{base}/models"), Format::OpenAi, false)
            }
        };
        let copilot = matches!(provider, Provider::GithubCopilot { .. });
        let copilot_auth = if copilot {
            Some(catalog_auth(&provider, self.1.as_ref()).await?)
        } else {
            None
        };
        let url = if copilot {
            let base = copilot_auth
                .as_ref()
                .and_then(|auth| auth.base_url.as_deref())
                .ok_or(CatalogError::InvalidCopilotTokenResponse)?;
            format!("{base}/models")
        } else {
            url
        };
        let uri = url::Url::parse(&url).map_err(|_| CatalogError::InvalidEndpoint)?;
        if !matches!(uri.scheme(), "http" | "https") || uri.host().is_none() {
            return Err(CatalogError::InvalidEndpoint);
        }
        let reference = ReferenceIndex::bundled();
        let catalog = reference.catalog_for_endpoint(&uri);
        let auth = if copilot || anonymous {
            copilot_auth
        } else {
            Some(catalog_auth(&provider, self.1.as_ref()).await?)
        };
        let transport = if copilot {
            copilot_transport(&url)
        } else {
            std::borrow::Cow::Borrowed(url.as_str())
        };
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        let mut cursors = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..PAGE_LIMIT {
            let mut target_url =
                url::Url::parse(transport.as_ref()).map_err(|_| CatalogError::InvalidEndpoint)?;
            if let Some(cursor) = &cursor {
                target_url.query_pairs_mut().append_pair("after_id", cursor);
            }
            let mut request = HttpRequest::get(target_url.as_str())
                .redirects(RedirectPolicy::None)
                .global_timeout(Duration::from_secs(12))
                .max_body_bytes(BYTE_LIMIT)
                .header("Accept", "application/json");
            if let Some(auth) = &auth {
                if let Some((name, value)) = crate::provider_auth::inference_auth_header(
                    provider.kind(),
                    auth.token.as_deref(),
                ) {
                    request = request.header(name, value);
                }
                for (key, value) in &auth.headers {
                    request = request.header(key, value);
                }
            }
            if format == Format::Anthropic {
                request = request.header("anthropic-version", "2023-06-01");
            }
            let (head, bytes) = http_port::send_bytes(request)
                .await
                .map_err(|e| transport_error(CatalogStage::Catalog, &e))?;
            if !head.is_success() {
                return Err(CatalogError::Http(CatalogStage::Catalog, head.status));
            }
            let parsed: Value =
                serde_json::from_slice(&bytes).map_err(|_| CatalogError::InvalidJson)?;
            let field = if matches!(format, Format::Codex | Format::Gemini) {
                "models"
            } else {
                "data"
            };
            let entries = parsed[field]
                .as_array()
                .ok_or(CatalogError::MissingModelList(field))?;
            for entry in entries {
                if let Some(model) = decode(
                    format,
                    entry,
                    reference,
                    catalog,
                    provider.open_code_plan().is_some(),
                ) && seen.insert(model.id.clone())
                {
                    rows.push(model);
                    if rows.len() == MODEL_LIMIT {
                        return Ok(rows);
                    }
                }
            }
            if format != Format::Anthropic || parsed["has_more"].as_bool() != Some(true) {
                break;
            }
            let next = clean(&parsed["last_id"]).ok_or(CatalogError::MissingCursor)?;
            if !cursors.insert(next.to_owned()) {
                return Err(CatalogError::RepeatedCursor);
            }
            cursor = Some(next.to_owned());
        }
        Ok(rows)
    }
}

fn clean(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
}

fn decode(
    format: Format,
    row: &Value,
    reference: &ReferenceIndex,
    catalog: Option<&str>,
    open_code: bool,
) -> Option<DiscoveredModel> {
    let id = clean(
        &row[match format {
            Format::Codex => "slug",
            Format::Gemini => "name",
            _ => "id",
        }],
    )?;
    let metadata = reference.lookup(catalog, id).unwrap_or_default();
    let decoded_name = if format == Format::Gemini {
        clean(&row["displayName"]).or_else(|| clean(&row["display_name"]))
    } else {
        clean(&row["name"]).or_else(|| clean(&row["display_name"]))
    };
    Some(DiscoveredModel {
        id: id.to_owned(),
        name: decoded_name.map(str::to_owned),
        family: clean(&row["canonical_id"])
            .or_else(|| clean(&row["family"]))
            .map(str::to_owned),
        capabilities: resolve_capabilities(metadata.mask, row),
        context_window: metadata.context_window,
        max_output_tokens: metadata.max_output_tokens,
        opencode_preset: open_code
            .then(|| {
                let mut protocols = row["api"]
                    .as_object()?
                    .iter()
                    .filter(|(_, api)| api.is_object())
                    .filter_map(|(key, _)| ModelApi::from_catalog_key(key));
                let api = protocols.next()?;
                protocols.next().is_none().then_some(api)
            })
            .flatten(),
    })
}

#[derive(Default)]
struct ReferenceIndex {
    bases: HashMap<&'static str, &'static str>,
    catalogs: HashMap<&'static str, HashMap<&'static str, Metadata>>,
    generic: HashMap<&'static str, Metadata>,
}

#[derive(Clone, Copy, Default)]
struct Metadata {
    mask: u16,
    context_window: Option<usize>,
    max_output_tokens: Option<usize>,
}

pub(crate) fn bundled_catalog(provider: &Provider) -> Option<&'static str> {
    let base = provider.base_url();
    let normalized = if provider.anthropic() && !base.trim_end_matches('/').ends_with("/v1") {
        format!("{}/v1", base.trim_end_matches('/'))
    } else {
        base
    };
    let uri = url::Url::parse(&normalized).ok()?;
    ReferenceIndex::bundled().catalog_for_base(&uri, uri.path())
}

pub(crate) fn bundled_model(provider: &Provider, id: &str) -> DiscoveredModel {
    let index = ReferenceIndex::bundled();
    let catalog = bundled_catalog(provider);
    let metadata = index.lookup(catalog, id).unwrap_or_default();
    DiscoveredModel {
        id: id.into(),
        name: None,
        family: None,
        capabilities: resolve_capabilities(metadata.mask, &Value::Null),
        context_window: metadata.context_window,
        max_output_tokens: metadata.max_output_tokens,
        opencode_preset: bundled_opencode_api(provider, id),
    }
}

pub(crate) fn bundled_opencode_api(provider: &Provider, id: &str) -> Option<ModelApi> {
    type Routes = HashMap<(&'static str, &'static str), ModelApi>;
    static PRESETS: OnceLock<Routes> = OnceLock::new();
    let plan = provider.open_code_plan()?;
    PRESETS
        .get_or_init(|| {
            include_str!("../data/opencode-apis.tsv")
                .lines()
                .filter(|line| !line.starts_with('#'))
                .filter_map(|line| {
                    let (plan, rest) = line.split_once('\t')?;
                    let (id, api) = rest.split_once('\t')?;
                    Some(((plan, id), ModelApi::from_catalog_key(api)?))
                })
                .collect()
        })
        .get(&(plan, id))
        .copied()
}

impl ReferenceIndex {
    fn bundled() -> &'static Self {
        static SNAPSHOT: OnceLock<ReferenceIndex> = OnceLock::new();
        SNAPSHOT.get_or_init(|| {
            let mut index = Self::default();
            for line in include_str!("../data/models-dev.tsv").lines() {
                if line.starts_with('#') {
                    continue;
                }
                let (tag, rest) = line.split_once('\t').expect("generated models.dev tag");
                let (key, value) = rest.split_once('\t').expect("generated models.dev row");
                let metadata = || {
                    let (mask, limits) = value.split_once('\t').expect("models.dev metadata");
                    let (context, output) = limits.split_once('\t').expect("models.dev limits");
                    let positive = |value: &str| value.parse::<usize>().ok().filter(|&n| n > 0);
                    Metadata {
                        mask: u16::from_str_radix(mask, 16).expect("models.dev mask"),
                        context_window: positive(context),
                        max_output_tokens: positive(output),
                    }
                };
                match tag {
                    "B" => {
                        index.bases.insert(key, value);
                    }
                    "S" => {
                        let (source, id) = key
                            .split_once('/')
                            .expect("generated models.dev catalog ID");
                        index
                            .catalogs
                            .entry(source)
                            .or_default()
                            .insert(id, metadata());
                    }
                    "G" => {
                        index.generic.insert(key, metadata());
                    }
                    _ => unreachable!("unknown generated models.dev tag"),
                }
            }
            index
        })
    }

    fn catalog_for_endpoint(&self, uri: &url::Url) -> Option<&'static str> {
        self.catalog_for_base(uri, uri.path().strip_suffix("/models")?)
    }

    fn catalog_for_base(&self, uri: &url::Url, path: &str) -> Option<&'static str> {
        let scheme = uri.scheme();
        let host = uri.host_str()?.to_ascii_lowercase();
        let authority = match uri.port() {
            Some(port) => format!("{host}:{port}"),
            None => host,
        };
        let path = path.trim_end_matches('/');
        self.bases
            .get(format!("{scheme}://{authority}{path}").as_str())
            .copied()
    }

    fn lookup(&self, catalog: Option<&str>, id: &str) -> Option<Metadata> {
        let qualified = id
            .split_once('/')
            .and_then(|(source, bare)| Some((self.catalogs.get(source)?, bare)));
        catalog
            .and_then(|source| self.catalogs.get(source)?.get(id).copied())
            .or_else(|| qualified.and_then(|(rows, bare)| rows.get(bare).copied()))
            .or_else(|| self.generic.get(id).copied())
            .or_else(|| qualified.and_then(|(_, bare)| self.generic.get(bare).copied()))
    }
}

fn modalities(items: [&Value; 2], input: bool) -> Option<Vec<ModelCapability>> {
    use ModelCapability::*;
    let mut provided = false;
    let mut capabilities = Vec::new();
    for items in items.into_iter().filter_map(Value::as_array) {
        provided = true;
        for value in items {
            let family = value
                .as_str()
                .unwrap_or_default()
                .split('/')
                .next()
                .unwrap_or_default();
            let cap = match (input, family) {
                (true, "text") => TextInput,
                (true, "image") => ImageInput,
                (true, "audio") => AudioInput,
                (true, "video") => VideoInput,
                (false, "text") => TextOutput,
                (false, "image") => ImageOutput,
                (false, "audio") => AudioOutput,
                (false, "embedding" | "embeddings") => Embeddings,
                _ => continue,
            };
            if !capabilities.contains(&cap) {
                capabilities.push(cap);
            }
        }
    }
    provided.then_some(capabilities)
}

fn resolve_capabilities(mask: u16, row: &Value) -> Vec<ModelCapability> {
    use ModelCapability::*;
    let reference = |cap: ModelCapability| mask & (1 << cap as u8) != 0;
    let mut resolved = modalities(
        [&row["modalities"]["input"], &row["input_modalities"]],
        true,
    )
    .unwrap_or_else(|| {
        [TextInput, ImageInput, AudioInput, VideoInput]
            .into_iter()
            .filter(|&cap| reference(cap))
            .collect()
    });
    let mut output = modalities(
        [&row["modalities"]["output"], &row["output_modalities"]],
        false,
    );
    if row["type"] == "embedding" {
        let reported = output.get_or_insert_with(Vec::new);
        if !reported.contains(&Embeddings) {
            reported.push(Embeddings);
        }
    }
    resolved.extend(output.unwrap_or_else(|| {
        [TextOutput, ImageOutput, AudioOutput, Embeddings]
            .into_iter()
            .filter(|&cap| reference(cap))
            .collect()
    }));
    let caps = &row["capabilities"];
    let flag = |value: &Value| value.as_bool().or_else(|| value["supported"].as_bool());
    let tools = [
        &caps["tools"],
        &caps["tool_call"],
        &caps["tool_calls"],
        &caps["supports_tool_calls"],
        &row["tool_call"],
    ]
    .into_iter()
    .filter_map(flag)
    .reduce(|a, b| a || b);
    let reasoning = [
        flag(&caps["reasoning"]),
        flag(&row["reasoning"]),
        row["supported_reasoning_levels"]
            .as_array()
            .map(|levels| !levels.is_empty()),
    ]
    .into_iter()
    .flatten()
    .reduce(|a, b| a || b);
    for (cap, reported) in [(Tools, tools), (Reasoning, reasoning)] {
        if reported.unwrap_or_else(|| reference(cap)) {
            resolved.push(cap);
        }
    }
    resolved
}

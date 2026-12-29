use crate::{
    ModelCapability,
    provider_auth::{ProviderKind, ProviderWire},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};
#[cfg(not(target_family = "wasm"))]
use std::{fs, io::Write};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Locale {
    #[serde(rename = "en-US")]
    EnUs,
    #[default]
    #[serde(rename = "zh-CN")]
    ZhCn,
}
impl Locale {
    pub const fn next(self) -> Self {
        match self {
            Self::EnUs => Self::ZhCn,
            Self::ZhCn => Self::EnUs,
        }
    }
    pub const fn tag(self) -> &'static str {
        match self {
            Self::EnUs => "en-US",
            Self::ZhCn => "zh-CN",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Provider {
    Openai {
        api_key: String,
        base_url: Option<String>,
    },
    OpenaiCompatible {
        base_url: String,
        api_key: String,
    },
    AnthropicCompatible {
        base_url: String,
        api_key: String,
    },
    GeminiCompatible {
        base_url: String,
        api_key: String,
    },
    GithubCopilot {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        github_token: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        auth_file: String,
    },
    Codex {
        base_url: Option<String>,
        api_key: Option<String>,
        auth_file: Option<String>,
    },
    OpenCodeZen {
        auth_file: String,
    },
    OpenCodeGo {
        auth_file: String,
    },
}
impl Default for Provider {
    fn default() -> Self {
        Self::Openai {
            api_key: String::new(),
            base_url: None,
        }
    }
}
impl Provider {
    pub fn base_url(&self) -> String {
        match self {
            Self::Openai { base_url, .. } => base_url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            Self::OpenaiCompatible { base_url, .. }
            | Self::AnthropicCompatible { base_url, .. }
            | Self::GeminiCompatible { base_url, .. } => base_url.clone(),
            Self::GithubCopilot { .. } => crate::provider_auth::COPILOT_DEFAULT_BASE.into(),
            Self::Codex { api_key: None, .. } => "https://chatgpt.com/backend-api/codex".into(),
            Self::Codex { base_url, .. } => base_url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            Self::OpenCodeZen { .. } => "https://opencode.ai/inference/openai/v1".into(),
            Self::OpenCodeGo { .. } => "https://opencode.ai/inference/go/openai/v1".into(),
        }
    }
    pub fn token(&self) -> Option<String> {
        match self {
            Self::Openai { api_key, .. }
            | Self::OpenaiCompatible { api_key, .. }
            | Self::AnthropicCompatible { api_key, .. }
            | Self::GeminiCompatible { api_key, .. } => Some(api_key.clone()),
            Self::Codex { api_key, .. } => api_key.clone(),
            Self::GithubCopilot { github_token, .. } => Some(github_token.clone()),
            Self::OpenCodeZen { .. } | Self::OpenCodeGo { .. } => None,
        }
    }
    pub fn anthropic(&self) -> bool {
        matches!(self, Self::AnthropicCompatible { .. })
    }

    pub(crate) fn kind(&self) -> ProviderKind {
        match self {
            Self::Openai { .. } => ProviderKind::Openai,
            Self::OpenaiCompatible { .. } => ProviderKind::OpenaiCompatible,
            Self::AnthropicCompatible { .. } => ProviderKind::Anthropic,
            Self::GeminiCompatible { .. } => ProviderKind::Gemini,
            Self::GithubCopilot { .. } => ProviderKind::GithubCopilot,
            Self::Codex {
                api_key: Some(_), ..
            } => ProviderKind::CodexApiKey,
            Self::Codex { .. } => ProviderKind::Codex,
            Self::OpenCodeZen { .. } => ProviderKind::OpenCodeZen,
            Self::OpenCodeGo { .. } => ProviderKind::OpenCodeGo,
        }
    }

    pub fn model_api(&self, model: &Model) -> ModelApi {
        if self.open_code_plan().is_some() {
            model
                .details
                .opencode_api
                .or(model.details.opencode_preset)
                .or_else(|| crate::model_discovery::bundled_opencode_api(self, &model.model_id))
                .unwrap_or_default()
        } else {
            model.details.api
        }
    }

    pub(crate) fn open_code_plan(&self) -> Option<&'static str> {
        match self {
            Self::OpenCodeZen { .. } => Some("zen"),
            Self::OpenCodeGo { .. } => Some("go"),
            _ => None,
        }
    }

    pub(crate) fn model_wire(&self, model: &Model) -> ProviderWire {
        match (self, self.model_api(model)) {
            (
                Self::Openai { .. }
                | Self::OpenaiCompatible { .. }
                | Self::OpenCodeZen { .. }
                | Self::OpenCodeGo { .. },
                ModelApi::Responses,
            ) => ProviderWire::Responses,
            (Self::OpenCodeZen { .. } | Self::OpenCodeGo { .. }, ModelApi::Messages) => {
                ProviderWire::Messages
            }
            _ => self.kind().route().0,
        }
    }

    pub(crate) fn inference_endpoint(
        &self,
        wire: ProviderWire,
        resolved_base: Option<&str>,
        model_id: &str,
        streamed: bool,
    ) -> Option<String> {
        if wire == ProviderWire::Gemini {
            let configured = resolved_base
                .map(str::to_owned)
                .unwrap_or_else(|| self.base_url());
            return crate::provider_auth::gemini_endpoint(&configured, model_id, streamed);
        }
        let configured = if let Some(plan) = self.open_code_plan() {
            let plan = if plan == "go" { "/go" } else { "" };
            let family = if wire == ProviderWire::Messages {
                "anthropic"
            } else {
                "openai"
            };
            format!("https://opencode.ai/inference{plan}/{family}/v1")
        } else {
            resolved_base
                .map(str::to_owned)
                .unwrap_or_else(|| self.base_url())
        };
        let base = configured.trim().trim_end_matches('/');
        if base.is_empty() {
            return None;
        }
        Some(match wire {
            ProviderWire::Messages => {
                format!("{}/v1/messages", base.strip_suffix("/v1").unwrap_or(base))
            }
            ProviderWire::ChatCompletions => format!("{base}/chat/completions"),
            ProviderWire::Responses | ProviderWire::CodexEvents => format!("{base}/responses"),
            ProviderWire::Gemini => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelApi {
    #[default]
    ChatCompletions,
    Responses,
    Messages,
}

impl ModelApi {
    pub(crate) fn from_catalog_key(key: &str) -> Option<Self> {
        match key {
            "chat-completions" => Some(Self::ChatCompletions),
            "responses" => Some(Self::Responses),
            "messages" => Some(Self::Messages),
            _ => None,
        }
    }
}

/// DL.AgentWebSearch.Choice
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebSearchProvider {
    #[default]
    Auto,
    Off,
    Native,
    Exa,
    Parallel,
    Tavily,
    Firecrawl,
    Tinyfish,
}

/// DL.AgentWebSearch.Settings
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebSearchSettings {
    pub provider: WebSearchProvider,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub exa_api_key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub parallel_api_key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tavily_api_key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub firecrawl_api_key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tinyfish_api_key: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelDetails {
    pub name: Option<String>,
    pub capabilities: Option<Vec<ModelCapability>>,
    pub context_window: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<usize>,
    pub api: ModelApi,
    // Separate from the old `api` field: earlier versions serialized Chat
    // Completions for OpenCode without offering any choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_api: Option<ModelApi>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opencode_preset: Option<ModelApi>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// JSON source preserves null and mixed arrays when saved in TOML.
    pub body_json: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ModelUpdate {
    pub details: ModelDetails,
    pub temperature: Option<f64>,
    pub max_completion_tokens: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Model {
    pub provider: String,
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<usize>,
    #[serde(skip_serializing_if = "ModelDetails::is_default")]
    pub details: ModelDetails,
}
impl ModelDetails {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
impl Model {
    fn initialize_request_options(&mut self, provider: &Provider, reference_output: Option<usize>) {
        let wire = provider.model_wire(self);
        if self.max_completion_tokens.is_none() && wire != ProviderWire::CodexEvents {
            self.max_completion_tokens = reference_output
                .filter(|&n| n > 0)
                .or_else(|| (wire == ProviderWire::Messages).then_some(8192));
        }
        // Move the old custom-header value into the dedicated field so clearing
        // that field does not make a migrated value come back.
        let legacy = self
            .details
            .headers
            .keys()
            .find(|name| name.eq_ignore_ascii_case("user-agent"))
            .cloned()
            .and_then(|name| self.details.headers.remove(&name))
            .and_then(|value| ModelDetails::parse_user_agent(&value).ok().flatten());
        if self.details.user_agent.is_none() {
            self.details.user_agent = legacy.or_else(|| Some(provider.default_user_agent().into()));
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningBudget {
    #[default]
    #[serde(rename = "none")]
    Off,
    Low,
    #[serde(alias = "medium")]
    Mid,
    High,
    Xhigh,
    Max,
}

impl ReasoningBudget {
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::Low,
        Self::Mid,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Low => "low",
            Self::Mid => "mid",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub locale: Locale,
    pub providers: BTreeMap<String, Provider>,
    pub models: BTreeMap<String, Model>,
    pub main_model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_model: Option<String>,
    pub fast_reasoning: Option<ReasoningBudget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_reasoning: Option<ReasoningBudget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_reasoning: Option<ReasoningBudget>,
    pub auto_title: bool,
    #[serde(skip_serializing_if = "crate::PromptSettings::is_default")]
    pub prompts: crate::PromptSettings,
    #[serde(default)]
    pub web_search: WebSearchSettings,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            locale: Locale::ZhCn,
            providers: BTreeMap::new(),
            models: BTreeMap::new(),
            main_model: String::new(),
            fast_model: None,
            fast_reasoning: None,
            worker_model: None,
            worker_reasoning: None,
            chat_reasoning: None,
            auto_title: true,
            prompts: Default::default(),
            web_search: Default::default(),
        }
    }
}
impl AppConfig {
    pub fn load(dir: &Path) -> Result<Self> {
        #[cfg(not(target_family = "wasm"))]
        let raw = {
            let path = dir.join("config.toml");
            if !path.exists() {
                let c = Self::default();
                c.save(dir)?;
                return Ok(c);
            }
            fs::read_to_string(path)?
        };
        #[cfg(target_family = "wasm")]
        let raw = {
            let Some(bytes) = crate::web_vfs::read_config_file("config.toml") else {
                let c = Self::default();
                c.save(dir)?;
                return Ok(c);
            };
            String::from_utf8(bytes).context("config.toml is not UTF-8")?
        };
        #[derive(Deserialize)]
        struct ConfigFile {
            #[serde(default)]
            explicit_model_parameters: bool,
            #[serde(default)]
            initialized_request_options: bool,
            #[serde(flatten)]
            config: AppConfig,
        }
        let ConfigFile {
            explicit_model_parameters,
            initialized_request_options,
            config: mut c,
        } = toml::from_str(&raw)?;
        let migrated = c.remove_legacy_default_seed();
        if !explicit_model_parameters {
            for model in c.models.values_mut() {
                if model.temperature == Some(1.0) && model.max_completion_tokens == Some(8192) {
                    model.temperature = None;
                    model.max_completion_tokens = None;
                }
            }
        }
        c.validate()?;
        c.retain_fast_model();
        if !initialized_request_options {
            for model in c.models.values_mut() {
                if let Some(provider) = c.providers.get(&model.provider) {
                    let reference =
                        crate::model_discovery::bundled_model(provider, &model.model_id);
                    model.initialize_request_options(provider, reference.max_output_tokens);
                }
            }
        }
        if migrated || !initialized_request_options {
            c.save(dir)?;
        }
        Ok(c)
    }

    /// Earlier builds seeded a keyless `openai` provider and `gpt-4.1` model.
    /// The adapter contract has no hidden default model, so drop exactly that
    /// untouched seed and leave every user-configured provider or model alone.
    fn remove_legacy_default_seed(&mut self) -> bool {
        let seeded = self.providers.get("openai").is_some_and(|provider| {
            matches!(
                provider,
                Provider::Openai { api_key, base_url } if api_key.is_empty() && base_url.is_none()
            )
        }) && self
            .models
            .get("default")
            .is_some_and(|model| model.provider == "openai" && model.model_id == "gpt-4.1");
        if !seeded {
            return false;
        }
        self.models.remove("default");
        if !self.models.values().any(|model| model.provider == "openai") {
            self.providers.remove("openai");
        }
        if self.configured_model(&self.main_model).is_none() {
            self.main_model = self
                .models
                .iter()
                .find(|(_, model)| self.providers.contains_key(&model.provider))
                .map(|(key, _)| key.clone())
                .unwrap_or_default();
        }
        true
    }
    pub fn save(&self, dir: &Path) -> Result<()> {
        #[derive(Serialize)]
        struct ConfigFile<'a> {
            explicit_model_parameters: bool,
            initialized_request_options: bool,
            #[serde(flatten)]
            config: &'a AppConfig,
        }
        let data = toml::to_string_pretty(&ConfigFile {
            explicit_model_parameters: true,
            initialized_request_options: true,
            config: self,
        })?;
        #[cfg(not(target_family = "wasm"))]
        {
            fs::create_dir_all(dir)?;
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            file.write_all(data.as_bytes())?;
            file.as_file().sync_all()?;
            file.persist(dir.join("config.toml"))?;
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = dir;
            crate::web_vfs::write_config_file_atomic("config.toml", data.as_bytes())
                .map_err(|err| anyhow::anyhow!(err))?;
        }
        Ok(())
    }

    pub(crate) fn add_provider_models(
        &mut self,
        provider: &str,
        ids: &[String],
        presets: &BTreeMap<String, ModelApi>,
    ) -> Result<bool> {
        ensure!(
            self.providers.contains_key(provider),
            "provider is not configured"
        );
        ensure!(
            ids.iter()
                .all(|id| !id.is_empty() && !id.chars().any(char::is_control)),
            "invalid model ID"
        );
        let mut seen: HashSet<_> = self
            .models
            .values()
            .filter(|model| model.provider == provider)
            .map(|model| model.model_id.clone())
            .collect();
        let mut changed = false;
        let source = &self.providers[provider];
        for id in ids {
            if !seen.insert(id.clone()) {
                continue;
            }
            let base = format!("{provider}/{id}");
            let key = (0..=self.models.len())
                .map(|n| {
                    if n == 0 {
                        base.clone()
                    } else {
                        format!("{base}-{}", n + 1)
                    }
                })
                .find(|key| !self.models.contains_key(key))
                .context("no free model configuration key")?;
            if self.models.is_empty() {
                self.main_model.clone_from(&key);
            }
            let reference = crate::model_discovery::bundled_model(source, id);
            let mut model = Model {
                provider: provider.into(),
                model_id: id.clone(),
                details: ModelDetails {
                    context_window: reference.context_window,
                    opencode_preset: source
                        .open_code_plan()
                        .and_then(|_| presets.get(id).copied()),
                    ..ModelDetails::default()
                },
                ..Model::default()
            };
            model.initialize_request_options(source, reference.max_output_tokens);
            self.models.insert(key, model);
            changed = true;
        }
        Ok(changed)
    }

    pub(crate) fn edit_provider_model(
        &mut self,
        provider: &str,
        key: &str,
        update: ModelUpdate,
    ) -> Result<()> {
        let source = self
            .providers
            .get(provider)
            .context("provider is not configured")?;
        let model = self
            .models
            .get_mut(key)
            .filter(|m| m.provider == provider)
            .context("model is not configured for this provider")?;
        ensure!(
            update
                .details
                .name
                .as_ref()
                .is_none_or(|name| !name.is_empty() && !name.chars().any(char::is_control)),
            "invalid model name"
        );
        ensure!(
            (update.details.context_window.is_some() || update.details.max_input_tokens.is_some())
                && update
                    .details
                    .context_window
                    .is_none_or(|window| window > 0)
                && update.details.max_input_tokens.is_none_or(|n| n > 0)
                && update.max_completion_tokens.is_none_or(|n| n > 0),
            "invalid token limit"
        );
        ensure!(
            update
                .temperature
                .is_none_or(|value| (0.0..=2.0).contains(&value)),
            "invalid temperature"
        );
        ensure!(
            source.open_code_plan().is_some()
                || (update.details.opencode_api.is_none()
                    && update.details.opencode_preset.is_none()
                    && (update.details.api == ModelApi::ChatCompletions
                        || (update.details.api == ModelApi::Responses
                            && matches!(
                                source,
                                Provider::Openai { .. } | Provider::OpenaiCompatible { .. }
                            )))),
            "this provider does not accept a model API override"
        );
        update
            .details
            .request_extras(source.open_code_plan().is_some())?;
        model.details = update.details;
        model.temperature = update.temperature;
        model.max_completion_tokens = update.max_completion_tokens;
        Ok(())
    }
    pub fn validate(&self) -> Result<()> {
        crate::web_search::validate_settings(&self.web_search)?;
        if self.models.is_empty() {
            return Ok(());
        }
        let m = self
            .models
            .get(&self.main_model)
            .context("main model is not configured")?;
        ensure!(
            self.providers.contains_key(&m.provider),
            "model provider is not configured"
        );
        Ok(())
    }

    /// Converts the unshipped prototype configuration into the explicit
    /// provider vocabulary. There is intentionally no compatibility path:
    /// callers must write a new configuration after this operation.
    pub fn provider_kind(&self, name: &str) -> Result<&'static str> {
        match self
            .providers
            .get(name)
            .context("provider is not configured")?
        {
            Provider::Openai { .. } => Ok("openai"),
            Provider::OpenaiCompatible { .. } => Ok("openai-compatible"),
            Provider::AnthropicCompatible { .. } => Ok("anthropic"),
            Provider::GeminiCompatible { .. } => Ok("gemini"),
            Provider::GithubCopilot { .. } => Ok("github-copilot"),
            Provider::Codex {
                api_key: Some(_), ..
            } => Ok("codex-api-key"),
            Provider::Codex { api_key: None, .. } => Ok("codex"),
            Provider::OpenCodeZen { .. } => Ok("opencode-zen"),
            Provider::OpenCodeGo { .. } => Ok("opencode-go"),
        }
    }

    pub fn configure_auth_file(&mut self, name: &str, auth_file: String) -> Result<()> {
        match self
            .providers
            .get_mut(name)
            .context("provider is not configured")?
        {
            Provider::Codex {
                api_key,
                auth_file: slot,
                ..
            } => {
                ensure!(
                    api_key.is_none(),
                    "Codex API key and OAuth credentials are mutually exclusive"
                );
                *slot = Some(auth_file);
            }
            Provider::OpenCodeZen {
                auth_file: slot, ..
            }
            | Provider::OpenCodeGo {
                auth_file: slot, ..
            } => *slot = auth_file,
            Provider::GithubCopilot {
                auth_file: slot,
                github_token,
            } => {
                *slot = auth_file;
                github_token.clear();
            }
            _ => bail!("provider does not use an OAuth credential file"),
        }
        Ok(())
    }
    pub fn main(&self) -> Option<(&Provider, &Model)> {
        self.configured_model(&self.main_model)
    }
    pub(crate) fn configured_model(&self, key: &str) -> Option<(&Provider, &Model)> {
        let m = self.models.get(key)?;
        Some((self.providers.get(&m.provider)?, m))
    }
    pub(crate) fn retain_fast_model(&mut self) {
        if self
            .fast_model
            .as_ref()
            .is_some_and(|key| self.configured_model(key).is_none())
        {
            self.fast_model = None;
        }
        if self
            .worker_model
            .as_ref()
            .is_some_and(|key| self.configured_model(key).is_none())
        {
            self.worker_model = None;
        }
    }
    pub(crate) fn execution_model(&self, delegated: bool) -> Option<(&Provider, &Model)> {
        self.configured_model(if delegated {
            self.worker_model.as_deref().unwrap_or(&self.main_model)
        } else {
            &self.main_model
        })
    }

    pub fn reasoning_options(&self, key: &str) -> Vec<ReasoningBudget> {
        let Some((provider, model)) = self.configured_model(key) else {
            return Vec::new();
        };
        crate::reasoning::choices(provider, model)
    }
    pub(crate) fn fast(&self) -> Option<(&Provider, &Model)> {
        self.configured_model(self.fast_model.as_deref().unwrap_or(&self.main_model))
    }
    pub fn fast_supports_reasoning(&self) -> bool {
        self.fast().is_some_and(|(provider, model)| {
            crate::reasoning::Profile::for_model(provider, model).is_configurable()
        })
    }
    pub fn chat_supports_reasoning(&self) -> bool {
        self.configured_model(&self.main_model)
            .is_some_and(|(provider, model)| {
                crate::reasoning::Profile::for_model(provider, model).is_configurable()
            })
    }
    pub fn configure(
        &mut self,
        name: String,
        kind: &str,
        base: String,
        key: String,
        model_id: String,
    ) {
        let p = match kind {
            "anthropic" => Provider::AnthropicCompatible {
                base_url: base,
                api_key: key,
            },
            "gemini" => Provider::GeminiCompatible {
                base_url: base,
                api_key: key,
            },
            "openai-compatible" => Provider::OpenaiCompatible {
                base_url: base,
                api_key: key,
            },
            "github-copilot" => Provider::GithubCopilot {
                github_token: key,
                auth_file: String::new(),
            },
            "codex" => Provider::Codex {
                base_url: (!base.is_empty()).then_some(base),
                api_key: (!key.is_empty()).then_some(key),
                auth_file: None,
            },
            "opencode-zen" => Provider::OpenCodeZen {
                auth_file: String::new(),
            },
            "opencode-go" => Provider::OpenCodeGo {
                auth_file: String::new(),
            },
            _ => Provider::Openai {
                api_key: key,
                base_url: (!base.is_empty()).then_some(base),
            },
        };
        let reference = crate::model_discovery::bundled_model(&p, &model_id);
        let mut model = Model {
            provider: name.clone(),
            model_id,
            ..Default::default()
        };
        model.initialize_request_options(&p, reference.max_output_tokens);
        self.providers.insert(name, p);
        self.models.insert("default".into(), model);
        self.main_model = "default".into();
    }
}
#[cfg_attr(target_family = "wasm", allow(dead_code))]
pub fn config_dir(db: &Path) -> PathBuf {
    db.parent().unwrap_or(Path::new(".")).to_owned()
}

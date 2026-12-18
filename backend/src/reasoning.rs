//! Translation of ProviderModels.reasoningReference, reasoningProfile and reasoningOptions.
use crate::{
    Model, Provider, ReasoningBudget as Budget, model_discovery, provider_auth::ProviderWire,
};
use serde_json::Value;
use std::{collections::HashMap, sync::OnceLock};

#[derive(Clone, Copy)]
struct TokenRange {
    min: usize,
    max: Option<usize>,
}

#[derive(Clone, Copy, Default)]
struct Metadata {
    efforts: &'static str,
    toggle: bool,
    tokens: Option<TokenRange>,
}

fn catalog() -> &'static HashMap<(&'static str, &'static str), Metadata> {
    static CATALOG: OnceLock<HashMap<(&'static str, &'static str), Metadata>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        include_str!("../data/models-dev-reasoning.tsv")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(|line| {
                let parts: Vec<_> = line.split('\t').collect();
                let [source, id, efforts, toggle, min, max] = parts[..] else {
                    panic!("invalid generated reasoning row: {line}");
                };
                let min = min.parse().expect("generated reasoning minimum");
                let max = max.parse().expect("generated reasoning maximum");
                let tokens = (min > 0).then_some(TokenRange {
                    min,
                    max: (max > 0).then_some(max),
                });
                (
                    (source, id),
                    Metadata {
                        efforts,
                        toggle: toggle == "1",
                        tokens,
                    },
                )
            })
            .collect()
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Adapter {
    Standard,
    ThinkingType,
    DeepSeek,
    DashScope,
    Router,
    Anthropic,
    Gateway,
}

fn scope(provider: &Provider) -> Option<&'static str> {
    if matches!(provider, Provider::GithubCopilot { .. }) {
        return Some("github-copilot");
    }
    if provider.base_url().trim_end_matches('/') == "https://api.deepseek.com/v1" {
        return Some("deepseek");
    }
    model_discovery::bundled_catalog(provider)
}

fn adapter(scope: &str) -> Adapter {
    match scope {
        "deepseek" => Adapter::DeepSeek,
        "moonshotai"
        | "moonshotai-cn"
        | "zai"
        | "zai-coding-plan"
        | "zhipuai"
        | "zhipuai-coding-plan" => Adapter::ThinkingType,
        "alibaba"
        | "alibaba-cn"
        | "alibaba-coding-plan"
        | "alibaba-coding-plan-cn"
        | "alibaba-token-plan"
        | "alibaba-token-plan-cn" => Adapter::DashScope,
        "openrouter" => Adapter::Router,
        "anthropic" => Adapter::Anthropic,
        "opencode" | "opencode-go" => Adapter::Gateway,
        _ => Adapter::Standard,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Switch {
    ThinkingType,
    EnableThinking,
    ReasoningEnabled,
    Adaptive,
}

impl Switch {
    fn apply(self, body: &mut Value, enabled: bool) {
        match self {
            Self::ThinkingType => {
                body["thinking"]["type"] = if enabled { "enabled" } else { "disabled" }.into();
            }
            Self::EnableThinking => body["enable_thinking"] = enabled.into(),
            Self::ReasoningEnabled => body["reasoning"]["enabled"] = enabled.into(),
            Self::Adaptive => {
                body["thinking"]["type"] = if enabled { "adaptive" } else { "disabled" }.into();
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenField {
    ThinkingBudget,
    MessagesBudget,
    ReasoningMaxTokens,
}

impl TokenRange {
    fn budget(self, tier: Budget, output: Option<usize>) -> Option<usize> {
        let target = match tier {
            Budget::Off => return None,
            Budget::Low => 1024,
            Budget::Mid => 2048,
            Budget::High => 4096,
            Budget::Xhigh => 8192,
            Budget::Max => 16384,
        };
        let ceiling = self
            .max
            .into_iter()
            .chain(output.map(|n| n.saturating_sub(128)))
            .min();
        if ceiling.is_some_and(|n| n < self.min) {
            return None;
        }
        Some(target.min(ceiling.unwrap_or(target)).max(self.min))
    }
}

#[derive(Default)]
pub(crate) struct Profile {
    efforts: &'static str,
    effort_field: Option<&'static str>,
    none_effort: bool,
    switch: Option<Switch>,
    can_disable: bool,
    tokens: Option<(TokenField, TokenRange)>,
}

/// Present only the distinct request settings this model can actually send.
pub(crate) fn choices(provider: &Provider, model: &Model) -> Vec<Budget> {
    let profile = Profile::for_model(provider, model);
    let output = model.max_completion_tokens;
    let mut seen = Vec::new();
    let mut choices = Vec::new();
    let canonical = |budget| match budget {
        Budget::Off => &"none",
        Budget::Low => &"low",
        Budget::Mid => &"medium",
        Budget::High => &"high",
        Budget::Xhigh => &"xhigh",
        Budget::Max => &"max",
    };
    let mut levels = Budget::ALL;
    // Give native names first choice when several abstract budgets translate
    // to the same effort. Then retain distinct toggle/token settings.
    levels.sort_by_key(|&budget| {
        profile
            .effort(budget)
            .is_none_or(|(_, effort)| effort != *canonical(budget))
    });
    for budget in levels {
        let mut body = serde_json::json!({});
        profile.apply(&mut body, budget, output);
        if body != serde_json::json!({}) && !seen.contains(&body) {
            seen.push(body);
            choices.push(budget);
        }
    }
    choices.sort_by_key(|budget| Budget::ALL.iter().position(|b| b == budget));
    choices
}

impl Profile {
    pub(crate) fn for_model(provider: &Provider, model: &Model) -> Self {
        use ProviderWire::*;
        let wire = provider.model_wire(model);
        let id = model.model_id.as_str();
        let entries = catalog();
        let (adapter, metadata) = if let Some(scope) = scope(provider) {
            (adapter(scope), entries.get(&(scope, id)).copied())
        } else {
            // Unindexed compatible bases expose only the canonical family's
            // effort levels from models.dev; toggle and token dialects stay
            // scoped to a known provider.
            let source = match wire {
                Messages => return Self::default(),
                Gemini => "google",
                _ => "openai",
            };
            (
                Adapter::Standard,
                entries.get(&(source, id)).copied().map(|m| Metadata {
                    efforts: m.efforts,
                    ..Metadata::default()
                }),
            )
        };
        let Some(metadata) = metadata else {
            return Self::default();
        };
        let chat = wire == ChatCompletions;
        let messages = wire == Messages;
        let router = adapter == Adapter::Router;
        let anthropic = adapter == Adapter::Anthropic;
        let deepseek = adapter == Adapter::DeepSeek;
        let gateway = adapter == Adapter::Gateway;
        let dashscope = adapter == Adapter::DashScope;
        let claude =
            messages && (anthropic || (gateway && entries.contains_key(&("anthropic", id))));
        let legacy_claude = claude && matches!(id, "claude-opus-4-5" | "claude-opus-4-5-20251101");
        let adaptive = claude && !metadata.efforts.is_empty() && !legacy_claude;
        let switch = if adaptive {
            Some(Switch::Adaptive)
        } else if claude && metadata.tokens.is_some() {
            Some(Switch::ThinkingType)
        } else if !metadata.toggle {
            None
        } else if router && !messages {
            Some(Switch::ReasoningEnabled)
        } else if chat && dashscope {
            Some(Switch::EnableThinking)
        } else if (chat && (deepseek || gateway || adapter == Adapter::ThinkingType))
            || (messages && (deepseek || (gateway && !claude)))
        {
            Some(Switch::ThinkingType)
        } else {
            None
        };
        let tokens = metadata.tokens.and_then(|range| {
            let field = if claude {
                TokenField::MessagesBudget
            } else if router && !messages {
                TokenField::ReasoningMaxTokens
            } else if dashscope && chat {
                TokenField::ThinkingBudget
            } else {
                return None;
            };
            Some((field, range))
        });
        let effort_field = (!legacy_claude && (!messages || anthropic || gateway || deepseek))
            .then_some(match wire {
                ChatCompletions if !router => "reasoning_effort",
                ChatCompletions | Responses | CodexEvents => "reasoning.effort",
                Messages => "output_config.effort",
                Gemini => "generationConfig.thinkingConfig.thinkingLevel",
            });
        Self {
            efforts: metadata.efforts,
            effort_field,
            none_effort: deepseek && !messages && !chat && metadata.toggle,
            switch,
            can_disable: metadata.toggle,
            tokens,
        }
    }

    pub(crate) fn is_configurable(&self) -> bool {
        self.switch.is_some()
            || self.tokens.is_some()
            || (self.effort_field.is_some() && (!self.efforts.is_empty() || self.none_effort))
    }

    fn effort(&self, budget: Budget) -> Option<(&'static str, &'static str)> {
        let order: &[&str] = match budget {
            Budget::Off => &["none"],
            Budget::Low => &[
                "low", "minimal", "medium", "high", "xhigh", "max", "default",
            ],
            Budget::Mid => &[
                "medium", "high", "low", "minimal", "xhigh", "max", "default",
            ],
            Budget::High => &[
                "high", "medium", "xhigh", "low", "max", "minimal", "default",
            ],
            Budget::Xhigh => &[
                "xhigh", "high", "max", "medium", "low", "minimal", "default",
            ],
            Budget::Max => &[
                "max", "xhigh", "high", "medium", "low", "minimal", "default",
            ],
        };
        let field = self.effort_field?;
        order
            .iter()
            .copied()
            .find(|&level| {
                (level == "none" && self.none_effort)
                    || self.efforts.split(',').any(|effort| effort == level)
            })
            .map(|level| (field, level))
    }

    pub(crate) fn apply(&self, body: &mut Value, budget: Budget, output: Option<usize>) {
        let enabled = budget != Budget::Off;
        let switch = self
            .switch
            .filter(|&s| enabled || s != Switch::Adaptive || self.can_disable);
        if let Some((field, effort)) = self.effort(budget) {
            if let Some(s) = switch.filter(|&s| enabled && s != Switch::ReasoningEnabled) {
                s.apply(body, true);
            }
            let mut target = body;
            for part in field.split('.') {
                if !target.is_object() {
                    *target = serde_json::json!({});
                }
                target = &mut target[part];
            }
            *target = effort.into();
            return;
        }
        if enabled && let Some((field, range)) = self.tokens {
            let tokens = range.budget(budget, output);
            if field == TokenField::MessagesBudget {
                if let Some(n) = tokens {
                    Switch::ThinkingType.apply(body, true);
                    body["thinking"]["budget_tokens"] = n.into();
                }
                return;
            }
            if let Some(n) = tokens {
                if let Some(s) = switch.filter(|&s| s != Switch::ReasoningEnabled) {
                    s.apply(body, true);
                }
                match field {
                    TokenField::ThinkingBudget => body["thinking_budget"] = n.into(),
                    TokenField::ReasoningMaxTokens => body["reasoning"]["max_tokens"] = n.into(),
                    TokenField::MessagesBudget => unreachable!(),
                }
                return;
            }
        }
        if let Some(s) = switch {
            s.apply(body, enabled);
        }
    }
}

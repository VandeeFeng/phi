use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::{ImageInputLimits, PromptCacheRetention};
use crate::provider::ProviderApi;

pub const MODEL_CATALOG_SCHEMA_VERSION: u32 = 2;
pub const DEFAULT_CUSTOM_MODEL_CONTEXT_WINDOW: u64 = 128_000;
pub const DEFAULT_CUSTOM_MODEL_MAX_TOKENS: u64 = 16_384;

/// Defines the model an Agent executes with: provider identity, API, capabilities, limits, and cost.
/// The SDK can use this descriptor without a catalog entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDescriptor {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub api: ProviderApi,
    pub reasoning: bool,
    pub input: Vec<ModelInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ImageInputLimits>,
    pub context_window: u64,
    pub max_output_tokens: u64,
    pub cost: ModelCost,
}

pub type ProviderModels = BTreeMap<String, ModelDescriptor>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    pub const ALL: [Self; 7] = [
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == value)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

impl ModelDescriptor {
    pub fn supported_thinking_levels(&self) -> Vec<ThinkingLevel> {
        let Some(support) = crate::provider::generation::reasoning_support(self)
            .filter(|support| support.levels().is_some())
        else {
            return ThinkingLevel::ALL.to_vec();
        };
        ThinkingLevel::ALL
            .into_iter()
            .filter(|level| match level {
                ThinkingLevel::Off => support.refusal(&rig::completion::Reasoning::Off).is_none(),
                _ => support.named(level.as_str()).is_ok(),
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelInput {
    Text,
    Image,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tiers: Vec<ModelCostTier>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCostTier {
    pub input_tokens_above: u64,
    pub input: f64,
    pub output: f64,
    #[serde(default)]
    pub cache_read: f64,
    #[serde(default)]
    pub cache_write: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogManifest {
    pub schema_version: u32,
    pub generated_at: String,
    pub providers: BTreeMap<String, ManifestProvider>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestProvider {
    pub source: CatalogSource,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UserCatalogConfig {
    pub providers: BTreeMap<String, UserProviderConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct UserProviderConfig {
    pub api: Option<ProviderApi>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub prompt_cache: Option<PromptCacheRetention>,
    pub models: BTreeMap<String, ModelOverride>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ModelOverride {
    pub reasoning: Option<bool>,
    pub input: Option<Vec<ModelInput>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_limits: Option<ImageInputLimits>,
    pub context_window: Option<u64>,
    #[serde(rename = "maxTokens")]
    pub max_output_tokens: Option<u64>,
    pub cost: Option<ModelCostOverride>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ModelCostOverride {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
    pub tiers: Option<Vec<ModelCostTier>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CatalogStore {
    pub schema_version: u32,
    #[serde(default)]
    pub sources: BTreeMap<String, SourceState>,
    #[serde(default)]
    pub providers: BTreeMap<String, StoredProvider>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct SourceState {
    pub checked_at: Option<i64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StoredProvider {
    pub models: ProviderModels,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogSource {
    #[serde(rename = "models.dev")]
    ModelsDev,
    #[serde(rename = "openai-codex")]
    OpenAiCodex,
    #[serde(rename = "openrouter")]
    OpenRouter,
}

impl CatalogSource {
    pub(crate) const ALL: [Self; 3] = [Self::ModelsDev, Self::OpenAiCodex, Self::OpenRouter];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ModelsDev => "models.dev",
            Self::OpenAiCodex => "openai-codex",
            Self::OpenRouter => "openrouter",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reasoning_descriptor() -> ModelDescriptor {
        ModelDescriptor {
            provider: "openai".to_string(),
            id: "reasoning-model".to_string(),
            name: "Reasoning Model".to_string(),
            api: ProviderApi::OpenAiResponses,
            reasoning: true,
            input: vec![ModelInput::Text],
            input_limits: None,
            context_window: 128_000,
            max_output_tokens: 16_384,
            cost: ModelCost::default(),
        }
    }

    #[test]
    fn thinking_choices_follow_rig() {
        let descriptor = reasoning_descriptor();
        assert_eq!(descriptor.supported_thinking_levels(), ThinkingLevel::ALL);

        let mut listed = descriptor.clone();
        listed.id = "gpt-4o".into();
        assert_eq!(listed.supported_thinking_levels(), [ThinkingLevel::Off]);
        listed.provider = "google".into();
        listed.api = ProviderApi::GeminiGenerateContent;
        listed.id = "gemini-2.5-flash".into();
        assert_eq!(
            listed.supported_thinking_levels(),
            [
                ThinkingLevel::Off,
                ThinkingLevel::Low,
                ThinkingLevel::Medium,
                ThinkingLevel::High,
            ]
        );
    }

    proptest::proptest! {
        #[test]
        fn offered_thinking_levels_prepare_without_fallback(
            api in proptest::sample::select(vec![
                ProviderApi::OpenAiResponses, ProviderApi::OpenAiCodexResponses,
                ProviderApi::GeminiGenerateContent, ProviderApi::AnthropicMessages,
            ]),
            model in proptest::sample::select(vec![
                "gpt-4o", "gpt-5.6-sol", "gemini-2.5-flash", "claude-sonnet-4-5", "unlisted-model",
            ]),
        ) {
            let mut descriptor = reasoning_descriptor();
            descriptor.api = api;
            descriptor.id = model.into();
            for level in descriptor.supported_thinking_levels() {
                proptest::prop_assert!(crate::provider::generation::ReasoningSettings::new(
                    &descriptor, Some(level.as_str()), None,
                ).is_ok());
            }
        }
    }
}

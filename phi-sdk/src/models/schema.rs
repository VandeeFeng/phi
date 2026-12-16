use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{ImageInputLimits, PromptCacheConfig};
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
pub struct CustomCatalogConfig {
    pub providers: BTreeMap<String, UserProviderConfig>,
}

impl CustomCatalogConfig {
    pub(super) fn parse(bytes: &[u8]) -> anyhow::Result<Self> {
        let value: Value = serde_json::from_slice(bytes)?;
        CATALOG_SHAPE_GUARD.validate(&value, "")?;
        // Decode the source to retain Serde's duplicate-field checks.
        serde_json::from_slice(bytes).map_err(Into::into)
    }
}

use CatalogShape::{List, Map, Nullable, Object, Text};

// Reject Serde's alternate representations; typed decoding still owns field values and defaults.
const CATALOG_SHAPE_GUARD: CatalogShape = Object(&[(
    "providers",
    Map(&Object(&[
        ("api", Nullable(&Text)),
        (
            "promptCache",
            Nullable(&Object(&[("mode", Text), ("ttl", Text)])),
        ),
        (
            "models",
            Map(&Object(&[
                ("input", Nullable(&List(&Text))),
                (
                    "inputLimits",
                    Nullable(&Object(&[("images", Object(&[("resize", Object(&[]))]))])),
                ),
                (
                    "cost",
                    Nullable(&Object(&[("tiers", Nullable(&List(&Object(&[]))))])),
                ),
            ])),
        ),
    ])),
)]);

enum CatalogShape {
    Object(&'static [(&'static str, Self)]),
    Map(&'static Self),
    List(&'static Self),
    Nullable(&'static Self),
    Text,
}

impl CatalogShape {
    fn validate(&self, value: &Value, path: &str) -> anyhow::Result<()> {
        let location = if path.is_empty() { "root" } else { path };
        match (self, value) {
            (Object(fields), Value::Object(object)) => {
                for (key, shape) in *fields {
                    if let Some(value) = object.get(*key) {
                        shape.validate(value, &format!("{path}/{key}"))?;
                    }
                }
            }
            (Map(shape), Value::Object(object)) => {
                for (key, value) in object {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    shape.validate(value, &format!("{path}/{key}"))?;
                }
            }
            (List(shape), Value::Array(items)) => {
                for (index, value) in items.iter().enumerate() {
                    shape.validate(value, &format!("{path}/{index}"))?;
                }
            }
            (Nullable(_), Value::Null) | (Text, Value::String(_)) => {}
            (Nullable(shape), _) => shape.validate(value, path)?,
            (Object(_) | Map(_), _) => anyhow::bail!("{location}: expected a JSON object"),
            (List(_), _) => anyhow::bail!("{location}: expected a JSON array"),
            (Text, _) => anyhow::bail!("{location}: expected a JSON string"),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct UserProviderConfig {
    pub api: Option<ProviderApi>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub prompt_cache: Option<PromptCacheConfig>,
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

    #[test]
    fn catalog_requires_json_shapes() {
        use serde_json::json;

        let valid = json!({"providers": {"local": {
            "api": "anthropic-messages",
            "promptCache": {"mode": "explicit", "ttl": "1h"},
            "models": {"test~/v1": {
                "input": ["text", "image"],
                "inputLimits": {"images": {"resize": {}}},
                "cost": {"tiers": [{"inputTokensAbove": 100, "input": 1, "output": 2}]}
            }}
        }}});
        CustomCatalogConfig::parse(&serde_json::to_vec(&valid).unwrap()).unwrap();

        let reject = |path: &str, invalid, expected| {
            let mut document = valid.clone();
            *document.pointer_mut(path).unwrap() = invalid;
            let bytes = serde_json::to_vec(&document).unwrap();
            let error = CustomCatalogConfig::parse(&bytes).unwrap_err();
            let location = if path.is_empty() { "root" } else { path };
            assert_eq!(
                error.to_string(),
                format!("{location}: expected a JSON {expected}")
            );
        };

        let model = "/providers/local/models/test~0~1v1";
        for path in [
            "",
            "/providers",
            "/providers/local",
            "/providers/local/models",
            "/providers/local/promptCache",
        ] {
            reject(path, json!([]), "object");
        }
        for field in [
            "",
            "/inputLimits",
            "/inputLimits/images",
            "/inputLimits/images/resize",
            "/cost",
        ] {
            reject(&format!("{model}{field}"), json!([]), "object");
        }
        reject(
            "/providers/local/promptCache",
            json!(["explicit", "1h"]),
            "object",
        );
        reject(
            &format!("{model}/cost/tiers/0"),
            json!([100, 1, 2]),
            "object",
        );
        reject(&format!("{model}/input"), json!({}), "array");

        for (path, tag) in [
            ("/providers/local/api", "anthropic-messages"),
            ("/providers/local/promptCache/mode", "explicit"),
            ("/providers/local/promptCache/ttl", "1h"),
            (&format!("{model}/input/0"), "text"),
        ] {
            reject(path, json!({(tag): null}), "string");
        }
    }

    #[test]
    fn catalog_keeps_serde_rules() {
        let config = CustomCatalogConfig::parse(
            br#"{"providers":{"local":{"promptCache":null,"models":{"test":{"input":null,"inputLimits":null,"cost":{"tiers":null}}}}}}"#,
        )
        .unwrap();
        let provider = &config.providers["local"];
        assert!(provider.prompt_cache.is_none());
        let model = &provider.models["test"];
        assert!(model.input.is_none() && model.input_limits.is_none());
        assert!(model.cost.as_ref().unwrap().tiers.is_none());

        for (document, expected) in [
            (r#"{"providers":[],"typo":}"#, "expected value"),
            (
                r#"{"providers":{"local":{"promptCache":{"ttl":"5m","ttl":"1h"}}}}"#,
                "duplicate field `ttl`",
            ),
            (
                r#"{"providers":{"local":{"promptCache":{"til":"5m"}}}}"#,
                "unknown field `til`",
            ),
        ] {
            let error = CustomCatalogConfig::parse(document.as_bytes()).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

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

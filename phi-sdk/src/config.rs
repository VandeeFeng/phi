use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use crate::provider::ProviderApi;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum AgentMode {
    #[default]
    Default,
    Plan,
}

impl AgentMode {
    pub fn from_name(name: Option<&str>) -> Self {
        match name {
            Some(name) if name.eq_ignore_ascii_case("plan") => Self::Plan,
            _ => Self::Default,
        }
    }

    pub(crate) fn prompt(self, prompt_override: Option<&str>) -> Option<&str> {
        prompt_override.or(match self {
            Self::Default => None,
            Self::Plan => Some(crate::agent::options::PLAN_MODE_PROMPT),
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Plan => "plan",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiReasoningMode {
    Pro,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiReasoningContext {
    Auto,
    AllTurns,
    CurrentTurn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiReasoningSummary {
    Auto,
    Concise,
    Detailed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct OpenAiReasoningConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<OpenAiReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<OpenAiReasoningMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<OpenAiReasoningContext>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<OpenAiReasoningSummary>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptCacheMode {
    #[default]
    Automatic,
    Explicit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum PromptCacheRetention {
    #[serde(rename = "off")]
    None,
    #[default]
    #[serde(rename = "5m")]
    Short,
    #[serde(rename = "1h")]
    Long,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromptCacheConfig {
    pub mode: PromptCacheMode,
    pub ttl: PromptCacheRetention,
}

#[derive(Debug, Clone)]
pub struct CustomProviderConfig {
    pub api: ProviderApi,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub prompt_cache: Option<PromptCacheConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum CodemodeCache {
    Enabled(bool),
    Directory(#[serde(deserialize_with = "deserialize_cache_directory")] PathBuf),
}

impl Default for CodemodeCache {
    fn default() -> Self {
        Self::Enabled(true)
    }
}

impl CodemodeCache {
    pub(crate) fn directory(&self, config_dir: &Path) -> Option<PathBuf> {
        match self {
            Self::Enabled(true) => Some(config_dir.join("cache/codemode")),
            Self::Enabled(false) => None,
            Self::Directory(directory) => Some(config_dir.join(directory)),
        }
    }
}

fn deserialize_cache_directory<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let directory = <PathBuf as serde::Deserialize>::deserialize(deserializer)?;
    if directory.as_os_str().is_empty() {
        return Err(serde::de::Error::custom(
            "cache directory must not be empty",
        ));
    }
    Ok(directory)
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct CodemodeConfig {
    pub enabled: bool,
    pub inline_budget: usize,
    pub cache: CodemodeCache,
}

impl Default for CodemodeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            inline_budget: 0,
            cache: CodemodeCache::default(),
        }
    }
}

/// Policy for images opened by the builtin `Read` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ImageSettings {
    pub auto_resize: bool,
}

impl Default for ImageSettings {
    fn default() -> Self {
        Self { auto_resize: true }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ImageResizeLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    /// Maximum size of the encoded base64 string, not the source file.
    #[serde(rename = "maxBytes", skip_serializing_if = "Option::is_none")]
    pub max_base64_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jpeg_quality: Option<u8>,
}

impl ImageResizeLimits {
    pub(crate) fn with_fallback(self, fallback: Self) -> Self {
        Self {
            max_width: self.max_width.or(fallback.max_width),
            max_height: self.max_height.or(fallback.max_height),
            max_base64_bytes: self.max_base64_bytes.or(fallback.max_base64_bytes),
            jpeg_quality: self.jpeg_quality.or(fallback.jpeg_quality),
        }
    }
}

/// Model metadata for the `inputLimits.images.resize` configuration path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImageInputLimits {
    pub images: ModelImageLimits,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelImageLimits {
    pub resize: ImageResizeLimits,
}

#[derive(Debug, Clone, Copy, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct CompactionOverride {
    pub reserve_tokens: Option<u64>,
    pub keep_recent_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TelemetryGuardMode {
    #[default]
    #[serde(alias = "on")]
    Strict,
    Replace,
    Warn,
    Log,
    Off,
}

#[derive(Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelemetryGuard {
    pub mode: TelemetryGuardMode,
    pub keywords: Vec<String>,
}

impl std::fmt::Debug for TelemetryGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TelemetryGuard")
            .field("mode", &self.mode)
            .field("keyword_count", &self.keywords.len())
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeConfig {
    /// Application-owned identity captured with effective configuration during execution.
    pub switch: Option<String>,
    pub extensions: crate::extension::ExtensionConfig,
    pub default_thinking_level: Option<String>,
    pub openai_reasoning: Option<OpenAiReasoningConfig>,
    pub agent_mode: AgentMode,
    pub mode_prompt_override: Option<String>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub no_tools: Option<bool>,
    /// Selects built-in coding and discovery tools, Agent, and Task by exact registered name
    /// when no explicit runtime or Agent allowlist applies.
    /// If unset, selects Read, Bash, Edit, and Write. An empty list selects none of the
    /// tools this field controls. MCP tools are unaffected.
    pub default_tools: Option<Vec<String>>,
    /// Runtime-wide tool allowlist by name or `*` pattern; `None` keeps catalog defaults.
    pub selected_tools: Option<Vec<String>>,
    /// Runtime-wide tool exclusions by name or `*` pattern; take precedence over selection.
    pub excluded_tools: Vec<String>,
    pub images: ImageSettings,
    /// Forces new delegations to background without changing admitted work.
    pub agent_background: bool,
    pub no_context_files: Option<bool>,
    pub context_window: Option<u64>,
    pub reserve_tokens: Option<u64>,
    pub keep_recent_tokens: Option<u64>,
    /// Enables automatic compaction. Manual compaction remains available.
    pub compact_enabled: Option<bool>,
    /// Token budget overrides keyed by an exact `provider/modelId`.
    pub compaction_overrides: HashMap<String, CompactionOverride>,
    /// Maximum provider-requested retry wait, in milliseconds. Defaults to 60 seconds.
    /// Zero rejects positive provider delays without changing the local fallback.
    pub max_provider_retry_delay_ms: Option<u64>,
    /// Extra HTTP status retries per Agent streaming request. Defaults to zero.
    pub max_provider_http_retries: Option<u32>,
    pub telemetry_guard: TelemetryGuard,
    pub custom_providers: HashMap<String, CustomProviderConfig>,
}

impl RuntimeConfig {
    pub const DEFAULT_TOOLS: &[&str] = &["Read", "Bash", "Edit", "Write"];

    /// Applies a settings layer to the inherited startup selection.
    pub fn resolve_default_tools(inherited: Option<&[String]>, entries: &[String]) -> Vec<String> {
        let is_delta = |entry: &str| entry.starts_with(['+', '-']);
        let mut selected = if !entries.is_empty() && entries.iter().all(|entry| is_delta(entry)) {
            inherited.map_or_else(
                || {
                    Self::DEFAULT_TOOLS
                        .iter()
                        .map(|name| (*name).into())
                        .collect()
                },
                <[String]>::to_vec,
            )
        } else {
            entries
                .iter()
                .filter(|entry| !is_delta(entry))
                .cloned()
                .collect()
        };
        for entry in entries {
            if let Some(name) = entry.strip_prefix('+') {
                // A resolved name must not be interpreted as another modifier.
                if !is_delta(name) && !selected.iter().any(|current| current == name) {
                    selected.push(name.to_owned());
                }
            } else if let Some(name) = entry.strip_prefix('-') {
                selected.retain(|current| current != name);
            }
        }
        selected
    }

    pub fn default_thinking_level(&self) -> Option<&str> {
        self.default_thinking_level.as_deref()
    }

    pub fn resolve_context_window(&self) -> u64 {
        self.context_window.unwrap_or(128_000)
    }

    pub fn resolve_reserve_tokens(&self) -> u64 {
        self.reserve_tokens.unwrap_or(16_384)
    }

    pub fn resolve_keep_recent_tokens(&self) -> u64 {
        self.keep_recent_tokens.unwrap_or(20_000)
    }

    pub(crate) fn apply_compaction_override(&mut self, provider: &str, model: &str) {
        if let Some(budget) = self
            .compaction_overrides
            .get(&format!("{provider}/{model}"))
        {
            self.reserve_tokens = budget.reserve_tokens.or(self.reserve_tokens);
            self.keep_recent_tokens = budget.keep_recent_tokens.or(self.keep_recent_tokens);
        }
    }

    pub fn resolve_compact_enabled(&self) -> bool {
        self.compact_enabled.unwrap_or(true)
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentMode, CodemodeCache, CodemodeConfig, RuntimeConfig};
    use serde_json::json;

    #[test]
    fn codemode_config_uses_boolean_switch_and_camel_case_budget() {
        for enabled in [false, true] {
            for budget in [0, 17, 3000] {
                let value = json!({"enabled": enabled, "inlineBudget": budget});
                let config: CodemodeConfig = serde_json::from_value(value.clone()).unwrap();
                assert_eq!(config.enabled, enabled);
                assert_eq!(config.inline_budget, budget);
                assert_eq!(
                    serde_json::to_value(config).unwrap(),
                    json!({"enabled": enabled, "inlineBudget": budget, "cache": true})
                );
            }
        }
        assert!(!CodemodeConfig::default().enabled);
        assert!(!RuntimeConfig::default().extensions.codemode.enabled);
        for value in [
            json!({}),
            json!({"inlineBudget": 17}),
            json!({"cache": false}),
            json!({"cache": "/tmp/phi-cache"}),
        ] {
            let config: CodemodeConfig = serde_json::from_value(value).unwrap();
            assert!(!config.enabled);
        }
        let config: CodemodeConfig = serde_json::from_value(json!({"enabled": true})).unwrap();
        assert!(config.enabled);
        assert_eq!(config.inline_budget, 0);
        for invalid in [
            json!({"mode": "on"}),
            json!({"enabled": "true"}),
            json!({"enabled": 1}),
            json!({"enabled": null}),
            json!({"inline_budget": 0}),
            json!({"inlineBudget": -1}),
            json!({"inlineBudget": 1.5}),
            json!({"unknown": true}),
        ] {
            assert!(
                serde_json::from_value::<CodemodeConfig>(invalid.clone()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn codemode_cache_accepts_switch_or_directory() {
        for cache in [
            json!(true),
            json!(false),
            json!("/tmp/phi-cache"),
            json!("cache/custom"),
        ] {
            let config: CodemodeConfig = serde_json::from_value(json!({"cache": cache})).unwrap();
            assert_eq!(serde_json::to_value(config).unwrap()["cache"], cache);
        }
        let config: CodemodeConfig = serde_json::from_value(json!({})).unwrap();
        assert_eq!(serde_json::to_value(config).unwrap()["cache"], true);
        for cache in [json!(null), json!(0), json!({}), json!([]), json!("")] {
            assert!(serde_json::from_value::<CodemodeConfig>(json!({"cache": cache})).is_err());
        }
    }

    #[test]
    fn codemode_cache_resolves_against_global_config_directory() {
        let config_dir = std::path::Path::new("/tmp/phi-config");
        assert_eq!(
            CodemodeCache::default().directory(config_dir),
            Some(config_dir.join("cache/codemode"))
        );
        assert_eq!(CodemodeCache::Enabled(false).directory(config_dir), None);
        assert_eq!(
            CodemodeCache::Directory("custom".into()).directory(config_dir),
            Some(config_dir.join("custom"))
        );
        let absolute = config_dir.join("absolute");
        assert_eq!(
            CodemodeCache::Directory(absolute.clone()).directory(config_dir),
            Some(absolute)
        );
    }

    #[test]
    fn agent_mode_resolves_only_builtin_plan_semantics() {
        assert_eq!(AgentMode::from_name(Some("plan")), AgentMode::Plan);
        assert_eq!(AgentMode::from_name(Some("custom")), AgentMode::Default);
        assert_eq!(AgentMode::from_name(None), AgentMode::Default);
    }
}

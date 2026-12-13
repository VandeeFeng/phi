use super::catalog::{ResolvedToolGovernance, ToolRuntimeMetadata};
use crate::config::{AgentMode, RuntimeConfig};
use crate::core::turn::TurnToolPolicy;
use serde::Deserialize;
use std::collections::HashSet;

// Shared tool-selection and invocation declarations; parsing never authorizes execution.

pub(crate) fn canonical_tool_name(name: impl AsRef<str>) -> String {
    match name.as_ref() {
        "read" | "Read" => "Read",
        "write" | "Write" => "Write",
        "edit" | "Edit" => "Edit",
        "bash" | "Bash" => "Bash",
        "grep" | "Grep" => "Grep",
        "glob" | "Glob" => "Glob",
        "agent" | "Agent" => "Agent",
        "task" | "Task" => "Task",
        "codemode" | "Codemode" => "Codemode",
        "tool_search" | "toolsearch" | "ToolSearch" => "ToolSearch",
        other => other,
    }
    .to_string()
}

/// A tool setting value, not a tool definition or registration.
/// Selection/removal uses the name; pre-approval retains the invocation pattern.
/// Parsing never authorizes execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolRule {
    pub tool: String,
    pub pattern: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ToolRuleError {
    #[error("expected a tool name or Tool(pattern)")]
    InvalidName,
    #[error("expected Tool(pattern) with a nonempty, balanced pattern")]
    InvalidPattern,
    #[error("MCP tools must be configured in MCP settings")]
    UnsupportedMcp,
}

impl std::str::FromStr for ToolRule {
    type Err = ToolRuleError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (tool, pattern) = match value.trim().split_once('(') {
            Some((tool, pattern)) => (tool.trim(), invocation_pattern(pattern)?),
            None => (value.trim(), "**"),
        };
        validate_name(tool)?;
        Ok(Self {
            tool: canonical_tool_name(tool),
            pattern: pattern.to_string(),
        })
    }
}

fn validate_name(tool: &str) -> Result<(), ToolRuleError> {
    if tool.eq_ignore_ascii_case("mcp") || tool.to_ascii_lowercase().starts_with("mcp__") {
        return Err(ToolRuleError::UnsupportedMcp);
    }
    if tool.is_empty()
        || !tool
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_.-".contains(character))
    {
        return Err(ToolRuleError::InvalidName);
    }
    Ok(())
}

fn invocation_pattern(value: &str) -> Result<&str, ToolRuleError> {
    let pattern = value
        .strip_suffix(')')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .ok_or(ToolRuleError::InvalidPattern)?;
    let mut depth = 0;
    for character in pattern.chars() {
        match character {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth < 0 {
            return Err(ToolRuleError::InvalidPattern);
        }
    }
    if depth != 0 {
        return Err(ToolRuleError::InvalidPattern);
    }
    Ok(pattern)
}

impl<'de> Deserialize<'de> for ToolRule {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(RuleVisitor {
            validate: &|_| Ok(()),
        })
    }
}

struct RuleVisitor<'a> {
    validate: &'a dyn Fn(&ToolRule) -> Result<(), ToolRuleError>,
}

impl serde::de::Visitor<'_> for RuleVisitor<'_> {
    type Value = ToolRule;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a tool name or Tool(pattern) string")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        let rule = value.parse().map_err(E::custom)?;
        (self.validate)(&rule).map_err(E::custom)?;
        Ok(rule)
    }
}

impl TurnToolPolicy {
    pub(crate) fn validate(&self) -> Result<(), ToolRuleError> {
        for (tool, pattern) in &self.allowances {
            validate_name(tool)?;
            invocation_pattern(&format!("{pattern})"))?;
        }
        for tool in &self.removals {
            validate_name(tool)?;
        }
        Ok(())
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        self.allowances.extend(
            other
                .allowances
                .iter()
                .map(|(tool, pattern)| (canonical_tool_name(tool), pattern.clone())),
        );
        self.removals
            .extend(other.removals.iter().map(canonical_tool_name));
        self.allowances.sort();
        self.allowances.dedup();
        self.removals.sort();
        self.removals.dedup();
    }
}

/// Tool setting values parsed from a string list or comma-separated string.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolRules(pub Vec<ToolRule>);

impl ToolRules {
    pub fn deserialize_with_validation<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
        validate: &dyn Fn(&ToolRule) -> Result<(), ToolRuleError>,
    ) -> Result<Self, D::Error> {
        deserializer
            .deserialize_any(RulesVisitor { validate })
            .map(Self)
    }

    /// Normalizes whole-tool selection/removal, discarding invocation patterns.
    pub fn into_names(self) -> Vec<String> {
        let mut names = self.0.into_iter().map(|rule| rule.tool).collect::<Vec<_>>();
        names.sort();
        names.dedup();
        names
    }

    /// Retains invocation patterns as pre-approval intent; grants nothing.
    pub fn into_allowances(self) -> Vec<(String, String)> {
        let mut preapprovals = self
            .0
            .into_iter()
            .map(|rule| (rule.tool, rule.pattern))
            .collect::<Vec<_>>();
        preapprovals.sort();
        preapprovals.dedup();
        preapprovals
    }
}

impl<'de> Deserialize<'de> for ToolRules {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::deserialize_with_validation(deserializer, &|_| Ok(()))
    }
}

struct RulesVisitor<'a> {
    validate: &'a dyn Fn(&ToolRule) -> Result<(), ToolRuleError>,
}

impl<'de> serde::de::DeserializeSeed<'de> for RuleVisitor<'_> {
    type Value = ToolRule;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<ToolRule, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for RulesVisitor<'_> {
    type Value = Vec<ToolRule>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a YAML string list or comma-separated tool names")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
        let mut depth = 0;
        value
            .split(|character| {
                match character {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                character == ',' && depth == 0
            })
            .map(|value| {
                let rule = value.parse().map_err(E::custom)?;
                (self.validate)(&rule).map_err(E::custom)?;
                Ok(rule)
            })
            .collect()
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(
        self,
        mut sequence: A,
    ) -> Result<Self::Value, A::Error> {
        let mut rules = Vec::new();
        while let Some(rule) = sequence.next_element_seed(RuleVisitor {
            validate: self.validate,
        })? {
            rules.push(rule);
        }
        Ok(rules)
    }
}

#[derive(Clone, Default)]
struct ToolSelection {
    selected: Option<HashSet<String>>,
    excluded: HashSet<String>,
}

impl ToolSelection {
    fn new(selected: Option<&[String]>, excluded: &[String]) -> Self {
        Self {
            selected: selected.map(|names| names.iter().map(canonical_tool_name).collect()),
            excluded: excluded.iter().map(canonical_tool_name).collect(),
        }
    }

    fn allows(&self, matches: impl Fn(&HashSet<String>) -> bool) -> bool {
        !matches(&self.excluded) && self.selected.as_ref().is_none_or(matches)
    }

    fn allows_runtime(&self, tool_name: &str) -> bool {
        self.allows(|entries| {
            entries.contains(tool_name)
                || entries
                    .iter()
                    .any(|entry| matches_tool_pattern(entry, tool_name))
        })
    }
}

fn matches_tool_pattern(pattern: &str, tool_name: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return false;
    };
    let (middle, suffix) = rest.rsplit_once('*').unwrap_or(("", rest));
    let Some(mut remaining) = tool_name
        .strip_prefix(prefix)
        .and_then(|name| name.strip_suffix(suffix))
    else {
        return false;
    };
    for part in middle.split('*').filter(|part| !part.is_empty()) {
        let Some((_, rest)) = remaining.split_once(part) else {
            return false;
        };
        remaining = rest;
    }
    true
}

#[derive(Clone)]
pub(super) struct ToolAvailabilityPolicy {
    agent: ToolSelection,
    runtime: ToolSelection,
    default_builtins: Option<HashSet<String>>,
    mode_excluded_tools: HashSet<String>,
    pub(super) globally_disabled: bool,
}

impl ToolAvailabilityPolicy {
    pub(super) fn new(globally_disabled: bool) -> Self {
        Self {
            agent: ToolSelection::default(),
            runtime: ToolSelection::default(),
            default_builtins: None,
            mode_excluded_tools: HashSet::new(),
            globally_disabled,
        }
    }

    pub(super) fn set_agent_policy(&mut self, selected: Option<&[String]>, excluded: &[String]) {
        self.agent = ToolSelection::new(selected, excluded);
    }

    pub(super) fn set_runtime_policy(&mut self, config: &RuntimeConfig) {
        self.runtime = ToolSelection::new(config.selected_tools.as_deref(), &config.excluded_tools);
        self.default_builtins = config
            .default_tools
            .as_ref()
            .map(|names| names.iter().cloned().collect());
    }

    fn allows_selection(
        &self,
        name: &str,
        governance: &ResolvedToolGovernance,
        metadata: &ToolRuntimeMetadata,
    ) -> bool {
        let agent = matches!(governance, ResolvedToolGovernance::Phi { .. }).then_some(&self.agent);
        if !self.runtime.allows_runtime(name)
            || agent.is_some_and(|agent| !agent.allows(|names| names.contains(name)))
        {
            return false;
        }
        let explicit =
            self.runtime.selected.is_some() || agent.is_some_and(|agent| agent.selected.is_some());
        explicit
            || !metadata.uses_builtin_defaults
            || self.default_builtins.as_ref().map_or_else(
                || RuntimeConfig::DEFAULT_TOOLS.contains(&name),
                |names| names.contains(name),
            )
    }

    pub(super) fn set_mode(&mut self, mode: AgentMode) {
        self.mode_excluded_tools = match mode {
            AgentMode::Default => HashSet::new(),
            AgentMode::Plan => ["Write", "Edit"].into_iter().map(String::from).collect(),
        };
    }

    pub(super) fn is_available(
        &self,
        tool_name: &str,
        governance: &ResolvedToolGovernance,
        metadata: &ToolRuntimeMetadata,
    ) -> bool {
        if self.globally_disabled
            || self.mode_excluded_tools.contains(tool_name)
            || !self.allows_selection(tool_name, governance, metadata)
        {
            return false;
        }
        match governance {
            ResolvedToolGovernance::Phi { owner } => {
                let _ = owner;
                true
            }
            ResolvedToolGovernance::Delegated {
                owner,
                capability,
                authority,
            } => {
                let _ = owner;
                authority.is_available(capability)
            }
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[derive(Default, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Header {
        #[serde(default, rename = "allowed-tools")]
        tools: ToolRules,
    }

    #[test]
    fn default_tools_require_exact_registered_names() {
        use crate::{config::RuntimeConfig, tools::ToolOwner};

        let governance = ResolvedToolGovernance::Phi {
            owner: ToolOwner::Phi,
        };
        let mut policy = ToolAvailabilityPolicy::new(false);
        let selected = ["-bash", "+tool_search", "+Grep"].map(str::to_owned);
        policy.set_runtime_policy(&RuntimeConfig {
            default_tools: Some(RuntimeConfig::resolve_default_tools(None, &selected)),
            ..Default::default()
        });
        let metadata = ToolRuntimeMetadata {
            uses_builtin_defaults: true,
            ..Default::default()
        };
        assert!(policy.is_available("Bash", &governance, &metadata));
        assert!(policy.is_available("Grep", &governance, &metadata));
        assert!(!policy.is_available("ToolSearch", &governance, &metadata));
    }

    #[test]
    fn builtin_defaults_yield_to_explicit_selection() {
        let governance = ResolvedToolGovernance::Phi {
            owner: crate::tools::ToolOwner::Phi,
        };
        let builtin = ToolRuntimeMetadata {
            uses_builtin_defaults: true,
            ..Default::default()
        };
        let mut policy = ToolAvailabilityPolicy::new(false);
        policy.set_runtime_policy(&RuntimeConfig {
            default_tools: Some(vec![]),
            ..Default::default()
        });
        assert!(!policy.is_available("Read", &governance, &builtin));

        policy.set_agent_policy(Some(&["Grep".into(), "Write".into()]), &[]);
        assert!(policy.is_available("Grep", &governance, &builtin));
        assert!(!policy.is_available("Read", &governance, &builtin));

        policy.set_runtime_policy(&RuntimeConfig {
            default_tools: Some(vec![]),
            selected_tools: Some(vec!["G*".into(), "Write".into()]),
            excluded_tools: vec!["Glob".into()],
            ..Default::default()
        });
        policy.set_agent_policy(Some(&["Grep".into(), "Write".into(), "Read".into()]), &[]);
        policy.set_mode(AgentMode::Plan);
        assert!(policy.is_available("Grep", &governance, &builtin));
        assert!(!policy.is_available("Read", &governance, &builtin));
        assert!(!policy.is_available("Write", &governance, &builtin));

        policy.set_agent_policy(None, &[]);
        assert!(!policy.is_available("Glob", &governance, &builtin));
        policy.set_agent_policy(Some(&[]), &[]);
        assert!(!policy.is_available("Grep", &governance, &builtin));
    }

    #[test]
    fn composed_policy_intersects() {
        let sets = [
            None,
            Some(Vec::new()),
            Some(vec!["read".into()]),
            Some(vec!["Glob".into()]),
            Some(vec!["Read".into(), "Glob".into()]),
        ];
        let instance_denials = vec!["Glob".into()];
        let agent_denials = vec!["grep".into()];
        for instance in &sets {
            for agent in &sets {
                let left = ToolSelection::new(instance.as_deref(), &instance_denials);
                let right = ToolSelection::new(agent.as_deref(), &agent_denials);
                let mut policy = ToolPolicy {
                    allowed: instance.clone(),
                    disallowed: instance_denials.clone(),
                };
                policy.restrict(agent.as_deref(), &agent_denials);
                let combined = ToolSelection::new(policy.allowed.as_deref(), &policy.disallowed);
                for name in ["Read", "Glob", "Grep", "Write"] {
                    let contains = |names: &HashSet<String>| names.contains(name);
                    assert_eq!(
                        combined.allows(contains),
                        left.allows(contains) && right.allows(contains)
                    );
                }
            }
        }
    }

    #[test]
    fn runtime_patterns_match_entire_tool_name() {
        for (pattern, name, expected) in [
            ("*", "Bash", true),
            ("B**a*h", "Bash", true),
            ("Read*", "Read", true),
            ("Read*", "myRead", false),
            ("*Read", "ReadMore", false),
            ("B*sh", "bash", false),
            ("aa*aa", "aaa", false),
            ("mcp.*?", "mcp.read?", true),
            ("mcp.*?", "mcp.read", false),
        ] {
            assert_eq!(matches_tool_pattern(pattern, name), expected, "{pattern}");
        }
    }

    #[test]
    fn declarations_preserve_patterns_and_normalize_pool_names() {
        for value in ["[Read, 'Bash(git diff *)']", "read, bash(git diff *)"] {
            let header: Header =
                serde_yaml::from_str(&format!("---\r\nallowed-tools: {value}\r\n")).unwrap();
            assert_eq!(header.tools.clone().into_names(), ["Bash", "Read"]);
            assert_eq!(
                header.tools.into_allowances(),
                vec![
                    ("Bash".into(), "git diff *".into()),
                    ("Read".into(), "**".into()),
                ]
            );
        }
        let rules: ToolRules = serde_yaml::from_str("Read, Bash(echo a,b), Read").unwrap();
        assert_eq!(rules.into_names(), ["Bash", "Read"]);
    }

    #[test]
    fn retired_gateway_is_rejected_in_tool_settings() {
        for name in ["MCP", "mcp"] {
            assert!(matches!(
                name.parse::<ToolRule>(),
                Err(ToolRuleError::UnsupportedMcp)
            ));
            for policy in [
                TurnToolPolicy {
                    allowances: vec![(name.into(), "**".into())],
                    ..Default::default()
                },
                TurnToolPolicy {
                    removals: vec![name.into()],
                    ..Default::default()
                },
            ] {
                assert!(matches!(
                    policy.validate(),
                    Err(ToolRuleError::UnsupportedMcp)
                ));
            }
        }
    }

    #[test]
    fn empty_lists_and_duplicates_have_explicit_set_semantics() {
        let rules: ToolRules = serde_yaml::from_str("[]").unwrap();
        assert!(rules.into_names().is_empty());
        let rules: ToolRules =
            serde_yaml::from_str("[Read, read, 'Bash(echo (a,b))', 'Bash(echo (a,b))']").unwrap();
        assert_eq!(rules.clone().into_names(), ["Bash", "Read"]);
        assert_eq!(
            rules.into_allowances(),
            vec![
                ("Bash".into(), "echo (a,b)".into()),
                ("Read".into(), "**".into()),
            ]
        );
    }

    #[test]
    fn invalid_declarations_keep_field_and_source_location() {
        for value in [
            "[Read, 42]",
            "{Bash: true}",
            "null",
            "[mcp__server__tool]",
            "['Bash()']",
            "['Bash(foo))']",
            "['Bash((foo)']",
            "['Bash(foo)extra']",
            "['']",
            "''",
            "'Read,'",
            "'Read,,Bash'",
        ] {
            let error =
                serde_yaml::from_str::<Header>(&format!("---\r\nallowed-tools: {value}\r\n"))
                    .err()
                    .unwrap()
                    .to_string();
            assert!(error.contains("allowed-tools"), "{error}");
            assert!(error.contains("line 2"), "{error}");
            assert!(error.contains("column"), "{error}");
        }
    }
}

/// Available-tool selection and removal, independent of invocation permission.
#[derive(Debug, Clone, Default)]
pub struct ToolPolicy {
    pub allowed: Option<Vec<String>>,
    pub disallowed: Vec<String>,
}

impl ToolPolicy {
    pub(crate) fn restrict(&mut self, allowed: Option<&[String]>, disallowed: &[String]) {
        if let Some(allowed) = allowed {
            match &mut self.allowed {
                Some(current) => {
                    let allowed: HashSet<_> = allowed.iter().map(canonical_tool_name).collect();
                    current.retain(|name| allowed.contains(&canonical_tool_name(name)));
                }
                None => self.allowed = Some(allowed.to_vec()),
            }
        }
        self.disallowed.extend_from_slice(disallowed);
    }

    pub fn is_restricted(&self) -> bool {
        self.allowed.is_some() || !self.disallowed.is_empty()
    }
}

/// Agent access paths; Hidden withdraws reachability, not permission rules.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolExposure {
    #[default]
    Direct,
    Deferred,
    /// Callable through Codemode and eligible for inline declarations.
    /// ToolSearch can load it if its input schema is declarable.
    Codemode,
    Hidden,
}

pub(crate) fn is_schema_declarable(schema: &serde_json::Value) -> bool {
    use serde_json::Value;

    const MAX_PROPERTY_LEN: usize = 64;
    match schema {
        Value::Array(items) => items.iter().all(is_schema_declarable),
        Value::Object(fields) => fields.iter().all(|(key, value)| match key.as_str() {
            "properties" if value.is_object() => {
                value.as_object().unwrap().iter().all(|(name, schema)| {
                    !name.is_empty()
                        && name.len() <= MAX_PROPERTY_LEN
                        && name.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-')
                        })
                        && is_schema_declarable(schema)
                })
            }
            "const" | "enum" | "default" | "examples" => true,
            _ => is_schema_declarable(value),
        }),
        _ => true,
    }
}

//! Shortcut actions, default bindings, and user override policy.

use phi_sdk::agent_instance::BashCompletion;
use phi_tui::{InputContext, KeyBindingResolver, KeyInput};
use serde::Deserialize;
use serde_json::{Value, json};

use super::components::input::{PermissionChoice, UiAction};

pub(super) const SLASH_MENU: InputContext = InputContext::custom("slash_menu");
pub(super) const FILE_MENTIONS: InputContext = InputContext::custom("file_mentions");
const GLOBAL: &[InputContext] = &[InputContext::Global];
const PROMPT: &[InputContext] = &[InputContext::Editor, SLASH_MENU, FILE_MENTIONS];
const SUBMISSION: &[InputContext] = &[InputContext::Editor, SLASH_MENU];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptAction {
    Submit,
    FollowUp,
    Newline,
}

const USER_CONTEXTS: &[(&str, InputContext)] = &[
    ("global", InputContext::Global),
    ("editor", InputContext::Editor),
    ("slash_menu", SLASH_MENU),
    ("file_mentions", FILE_MENTIONS),
];

struct ActionSpec {
    id: &'static str,
    contexts: &'static [InputContext],
    action: UiAction,
    exposure: Exposure,
}

// Only user-configurable actions need editor help text.
#[derive(Clone, Copy)]
enum Exposure {
    Fixed,
    Configurable(&'static str),
}

const ACTIONS: &[ActionSpec] = &{
    use Exposure::{Configurable, Fixed};
    use PromptAction as P;
    use UiAction as A;
    const fn spec(
        id: &'static str,
        contexts: &'static [InputContext],
        action: UiAction,
        exposure: Exposure,
    ) -> ActionSpec {
        ActionSpec {
            id,
            contexts,
            action,
            exposure,
        }
    }
    [
        spec(
            "chat:submit",
            SUBMISSION,
            A::Prompt(P::Submit),
            Configurable("Submit or steer the active run."),
        ),
        spec(
            "chat:followUp",
            SUBMISSION,
            A::Prompt(P::FollowUp),
            Configurable("Submit a follow-up to the active run."),
        ),
        spec(
            "chat:newline",
            PROMPT,
            A::Prompt(P::Newline),
            Configurable("Insert a newline."),
        ),
        spec(
            "queue:edit",
            PROMPT,
            A::EditQueuedMessages,
            Configurable("Restore queued messages to the editor when available."),
        ),
        spec(
            "app:toggleTasks",
            GLOBAL,
            A::ToggleTasks,
            Configurable("Toggle task display."),
        ),
        spec(
            "app:toggleBlocks",
            GLOBAL,
            A::ToggleAllBlocksExpanded,
            Configurable(
                "Toggle expandable output in classic mode or Transcript Viewer in fullscreen.",
            ),
        ),
        spec("switch:previous", GLOBAL, A::CycleSwitch(-1), Fixed),
        spec("switch:next", GLOBAL, A::CycleSwitch(1), Fixed),
        spec(
            "thinking:decrease",
            GLOBAL,
            A::AdjustThinkingLevel(-1),
            Fixed,
        ),
        spec(
            "thinking:increase",
            GLOBAL,
            A::AdjustThinkingLevel(1),
            Fixed,
        ),
        spec(
            "permission:allowOnce",
            GLOBAL,
            A::Permission(PermissionChoice::AllowOnce),
            Fixed,
        ),
        spec(
            "permission:deny",
            GLOBAL,
            A::Permission(PermissionChoice::Deny),
            Fixed,
        ),
        spec(
            "bash:background",
            GLOBAL,
            A::BackgroundRunningBash(BashCompletion::Passive),
            Fixed,
        ),
        spec(
            "bash:backgroundAndResume",
            GLOBAL,
            A::BackgroundRunningBash(BashCompletion::Resume),
            Fixed,
        ),
    ]
};

const DEFAULT_BINDINGS: &[(&[InputContext], KeyInput, UiAction)] = &{
    use super::components::panel::activities::BASH_HANDOFF_KEYS;
    use KeyInput as K;
    use PromptAction as P;
    use UiAction as A;
    let [(passive_key, passive), (resume_key, resume)] = BASH_HANDOFF_KEYS;
    [
        (SUBMISSION, K::Enter, A::Prompt(P::Submit)),
        (SUBMISSION, K::AltEnter, A::Prompt(P::FollowUp)),
        (PROMPT, K::ShiftEnter, A::Prompt(P::Newline)),
        (PROMPT, K::AltUp, A::EditQueuedMessages),
        (GLOBAL, K::Ctrl('t'), A::ToggleTasks),
        (GLOBAL, K::Ctrl('o'), A::ToggleAllBlocksExpanded),
        (GLOBAL, K::CtrlUp, A::CycleSwitch(-1)),
        (GLOBAL, K::CtrlDown, A::CycleSwitch(1)),
        (GLOBAL, K::CtrlLeft, A::AdjustThinkingLevel(-1)),
        (GLOBAL, K::CtrlRight, A::AdjustThinkingLevel(1)),
        (
            GLOBAL,
            K::Ctrl('y'),
            A::Permission(PermissionChoice::AllowOnce),
        ),
        (GLOBAL, K::Ctrl('d'), A::Permission(PermissionChoice::Deny)),
        (GLOBAL, passive_key, A::BackgroundRunningBash(passive)),
        (GLOBAL, resume_key, A::BackgroundRunningBash(resume)),
    ]
};

// Fixed controls and terminal aliases stay reserved regardless of action exposure.
const EDITABLE_CTRL: &str = "fgklnopqrstuwxz";

struct KeySpec {
    names: &'static [&'static str],
    key: KeyInput,
    contexts: &'static [InputContext],
}

const SPECIAL_KEYS: &[KeySpec] = &[
    KeySpec {
        names: &["enter", "return"],
        key: KeyInput::Enter,
        contexts: SUBMISSION,
    },
    KeySpec {
        names: &["alt+enter"],
        key: KeyInput::AltEnter,
        contexts: SUBMISSION,
    },
    KeySpec {
        names: &["shift+enter", "ctrl+j"],
        key: KeyInput::ShiftEnter,
        contexts: PROMPT,
    },
    KeySpec {
        names: &["alt+up"],
        key: KeyInput::AltUp,
        contexts: PROMPT,
    },
];

#[derive(Default, Deserialize)]
pub(super) struct UserKeymap {
    #[serde(default)]
    bindings: Vec<KeymapBlock>,
}

#[derive(Deserialize)]
struct KeymapBlock {
    context: String,
    #[serde(deserialize_with = "read_entries")]
    bindings: Vec<(String, Value)>,
}

// Preserve duplicate JSON keys so they can be diagnosed rather than silently overwritten.
fn read_entries<'de, D>(input: D) -> Result<Vec<(String, Value)>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Entries;
    impl<'de> serde::de::Visitor<'de> for Entries {
        type Value = Vec<(String, Value)>;

        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("a map of keys to action names or null")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut entries = Vec::new();
            while let Some(entry) = map.next_entry()? {
                entries.push(entry);
            }
            Ok(entries)
        }
    }
    input.deserialize_map(Entries)
}

impl UserKeymap {
    pub(super) fn load() -> anyhow::Result<Self> {
        use anyhow::Context;
        let path = phi_sdk::workspace::phi_config_dir().join("keybindings.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .with_context(|| format!("invalid keybindings in {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub(super) fn compile(&self) -> (KeyBindingResolver<UiAction>, Vec<String>) {
        let mut resolver = KeyBindingResolver::new();
        for &(contexts, ref key, ref action) in DEFAULT_BINDINGS {
            for &context in contexts {
                resolver = resolver.bind(context, key.clone(), action.clone());
            }
        }
        let mut diagnostics = Vec::new();
        let mut seen = Vec::new();
        for block in &self.bindings {
            let Some(&(_, context)) = USER_CONTEXTS
                .iter()
                .find(|(name, _)| *name == block.context)
            else {
                diagnostics.push(format!("unsupported keybinding context: {}", block.context));
                continue;
            };
            for (name, id) in &block.bindings {
                let key = match parse_key(name) {
                    Ok(key) => key,
                    Err(error) => {
                        diagnostics.push(error);
                        continue;
                    }
                };
                if !editable_key(context, &key) {
                    diagnostics.push(format!("reserved keybinding: {name} in {}", block.context));
                    continue;
                }
                let action = match id {
                    Value::String(id) => {
                        let Some(spec) = ACTIONS.iter().find(|spec| spec.id == id) else {
                            diagnostics.push(format!("unknown action: {id}"));
                            continue;
                        };
                        if matches!(spec.exposure, Exposure::Fixed) {
                            diagnostics.push(format!("action is not configurable: {id}"));
                            continue;
                        }
                        if !spec.contexts.contains(&context) {
                            diagnostics
                                .push(format!("action {id} is not available in {}", block.context));
                            continue;
                        }
                        spec.action.clone()
                    }
                    Value::Null => UiAction::None,
                    _ => {
                        diagnostics.push(format!(
                            "invalid action for {name} in {}: expected a string or null",
                            block.context
                        ));
                        continue;
                    }
                };
                if seen.contains(&(context, key.clone())) {
                    diagnostics.push(format!("duplicate keybinding: {name} in {}", block.context));
                    continue;
                }
                seen.push((context, key.clone()));
                resolver = resolver.bind(context, key, action);
            }
        }
        (resolver, diagnostics)
    }
}

fn parse_key(name: &str) -> Result<KeyInput, String> {
    let name = name.trim().to_ascii_lowercase();
    if let Some(spec) = SPECIAL_KEYS
        .iter()
        .find(|spec| spec.names.contains(&name.as_str()))
    {
        Ok(spec.key.clone())
    } else if name == "escape" {
        Ok(KeyInput::Esc)
    } else {
        name.parse()
    }
}

fn editable_key(context: InputContext, key: &KeyInput) -> bool {
    match key {
        KeyInput::Ctrl(c) => EDITABLE_CTRL.contains(c.to_ascii_lowercase()),
        _ => SPECIAL_KEYS
            .iter()
            .any(|spec| &spec.key == key && spec.contexts.contains(&context)),
    }
}

pub(crate) fn keybindings_schema() -> Value {
    let contexts: Vec<_> = USER_CONTEXTS.iter().map(|&(name, context)| {
        let mut values: Vec<_> = ACTIONS.iter().filter_map(|spec| {
            let Exposure::Configurable(description) = spec.exposure else { return None };
            if !spec.contexts.contains(&context) {
                return None;
            }
            let defaults: Vec<_> = DEFAULT_BINDINGS.iter()
                .filter(|(contexts, _, action)| contexts.contains(&context) && action == &spec.action)
                .filter_map(|(_, key, _)| key_label(key))
                .collect();
            let description = if defaults.is_empty() {
                description.to_owned()
            } else {
                format!("{description} Default: {}.", defaults.join(" or "))
            };
            Some(json!({"const": spec.id, "description": description}))
        }).collect();
        values.push(json!({"type": "null", "description": "Unbind this key in this context, blocking global fallback."}));
        json!({
            "type": "object",
            "required": ["context", "bindings"],
            "properties": {
                "context": {"const": name},
                "bindings": {
                    "type": "object",
                    "propertyNames": {"pattern": key_pattern(context)},
                    "additionalProperties": {"anyOf": values},
                },
            },
        })
    }).collect();
    json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Phi keybindings",
        "description": "User overrides by context and key. Omitted keys retain their bindings. Phi checks duplicates after normalization.",
        "type": "object",
        "properties": {
            "$schema": {"type": "string"},
            "bindings": {"type": "array", "items": {"oneOf": contexts}},
        }
    })
}

fn key_pattern(context: InputContext) -> String {
    // Rust trims Unicode White_Space; ECMAScript \s has a slightly different set.
    const SPACE: &str =
        r"[\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]";
    let ctrl = spelling_pattern("ctrl+");
    let mut pattern = format!(
        "^{SPACE}*(?:{ctrl}[{EDITABLE_CTRL}{}]",
        EDITABLE_CTRL.to_ascii_uppercase()
    );
    for name in SPECIAL_KEYS
        .iter()
        .filter(|spec| spec.contexts.contains(&context))
        .flat_map(|spec| spec.names)
    {
        pattern.push('|');
        pattern.push_str(&spelling_pattern(name));
    }
    format!("{pattern}){SPACE}*$")
}

fn spelling_pattern(name: &str) -> String {
    use std::fmt::Write;
    let mut pattern = String::new();
    for c in name.chars() {
        match c {
            'a'..='z' => write!(pattern, "[{c}{}]", c.to_ascii_uppercase()).unwrap(),
            '+' => pattern.push_str(r"\+"),
            _ => unreachable!("unexpected key spelling: {name}"),
        }
    }
    pattern
}

pub(super) fn shortcut_hint(
    resolver: &KeyBindingResolver<UiAction>,
    context: InputContext,
    action: UiAction,
) -> Option<String> {
    resolver.bindings().iter().rev().find_map(|binding| {
        if (binding.context == context || binding.context == InputContext::Global)
            && binding.action == action
            && resolver.resolve(context, &binding.key).as_ref() == Some(&action)
        {
            key_label(&binding.key)
        } else {
            None
        }
    })
}

fn key_label(key: &KeyInput) -> Option<String> {
    Some(match *key {
        KeyInput::Ctrl(c) if c.is_ascii_uppercase() => format!("Ctrl+Shift+{c}"),
        KeyInput::Ctrl(c) => format!("Ctrl+{}", c.to_ascii_uppercase()),
        KeyInput::AltUp => "Alt+Up".into(),
        KeyInput::AltEnter => "Alt+Enter".into(),
        KeyInput::Enter => "Enter".into(),
        KeyInput::ShiftEnter => "Shift+Enter".into(),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bindings_reference_registered_actions_in_their_contexts() {
        for (index, spec) in ACTIONS.iter().enumerate() {
            assert!(
                ACTIONS[..index]
                    .iter()
                    .all(|other| spec.id != other.id && spec.action != other.action)
            );
        }
        for (contexts, key, action) in DEFAULT_BINDINGS {
            let spec = ACTIONS.iter().find(|spec| &spec.action == action).unwrap();
            for &context in *contexts {
                assert!(
                    spec.contexts.contains(&context),
                    "invalid context for {}",
                    spec.id
                );
                if matches!(spec.exposure, Exposure::Configurable(_)) {
                    assert!(
                        editable_key(context, key),
                        "uneditable default for {}",
                        spec.id
                    );
                    assert!(
                        key_label(key).is_some(),
                        "missing default label for {}",
                        spec.id
                    );
                }
            }
        }
    }

    #[test]
    fn schema_key_patterns_match_runtime_policy() {
        for &(name, context) in USER_CONTEXTS {
            let pattern = regex::Regex::new(&key_pattern(context)).unwrap();
            let controls = ('A'..='Z').map(|key| format!("\u{0085}Ctrl+{key} "));
            let other_keys = [
                "Return",
                "esc",
                "Enter",
                "Alt+Enter",
                "Shift+Enter",
                "Alt+Up",
                "x",
                "ctrl+k ctrl+x",
            ];
            for spelling in controls.chain(other_keys.into_iter().map(str::to_owned)) {
                let accepted = parse_key(&spelling).is_ok_and(|key| editable_key(context, &key));
                assert_eq!(pattern.is_match(&spelling), accepted, "{name}: {spelling}");
            }
        }
    }

    #[test]
    fn contextual_override_masks_fallback_and_preserves_other_contexts() {
        let map: UserKeymap = serde_json::from_str(
            r#"{
            "bindings": [
                {"context":"global", "bindings":{"ctrl+s":"app:toggleBlocks","ctrl+o":null}},
                {"context":"editor", "bindings":{"ctrl+s":null,"enter":null,"ctrl+k":"chat:submit"}}
            ]
        }"#,
        )
        .unwrap();
        let (bindings, diagnostics) = map.compile();
        assert!(diagnostics.is_empty());
        assert_eq!(
            bindings.resolve(InputContext::Editor, &KeyInput::Ctrl('s')),
            Some(UiAction::None)
        );
        assert_eq!(
            bindings.resolve(SLASH_MENU, &KeyInput::Ctrl('s')),
            Some(UiAction::ToggleAllBlocksExpanded)
        );
        assert_eq!(
            bindings.resolve(SLASH_MENU, &KeyInput::Enter),
            Some(UiAction::Prompt(PromptAction::Submit))
        );
        assert_eq!(
            bindings.resolve(InputContext::Global, &KeyInput::Ctrl('o')),
            Some(UiAction::None)
        );
        let action = UiAction::ToggleAllBlocksExpanded;
        assert_eq!(
            shortcut_hint(&bindings, InputContext::Editor, action.clone()),
            None
        );
        assert_eq!(
            shortcut_hint(&bindings, SLASH_MENU, action).as_deref(),
            Some("Ctrl+S")
        );
    }

    #[test]
    fn invalid_value_does_not_discard_valid_overrides() {
        let map: UserKeymap = serde_json::from_str(
            r#"{
            "bindings":[{"context":"editor","bindings":{
                "ctrl+n":false, "ctrl+k":"chat:submit", "enter":null
            }}]
        }"#,
        )
        .unwrap();
        let (bindings, diagnostics) = map.compile();
        assert_eq!(
            diagnostics,
            ["invalid action for ctrl+n in editor: expected a string or null"]
        );
        assert_eq!(
            bindings.resolve(InputContext::Editor, &KeyInput::Ctrl('k')),
            Some(UiAction::Prompt(PromptAction::Submit))
        );
        assert_eq!(
            bindings.resolve(InputContext::Editor, &KeyInput::Enter),
            Some(UiAction::None)
        );
    }

    #[test]
    fn rejects_reserved_keys_actions_and_duplicate_normalized_keys() {
        let map: UserKeymap = serde_json::from_str(r#"{
            "bindings": [
                {"context":"global", "bindings":{"ctrl+c":null,"ctrl+k":"permission:deny","ctrl+p":"chat:submit"}},
                {"context":"editor", "bindings":{"a":"chat:submit","ctrl+x ctrl+s":"chat:submit","ctrl+d":"chat:submit","ctrl+y":null,"enter":null,"return":"chat:submit"}}
            ]
        }"#).unwrap();
        let (bindings, diagnostics) = map.compile();
        assert_eq!(diagnostics.len(), 8);
        for message in [
            "action is not configurable: permission:deny",
            "action chat:submit is not available in global",
            "reserved keybinding: ctrl+d in editor",
            "reserved keybinding: ctrl+y in editor",
            "duplicate keybinding: return in editor",
        ] {
            assert!(diagnostics.iter().any(|diagnostic| diagnostic == message));
        }
        assert_eq!(
            bindings.resolve(InputContext::Editor, &KeyInput::Enter),
            Some(UiAction::None)
        );
        assert_eq!(
            bindings.resolve(InputContext::Editor, &KeyInput::Ctrl('d')),
            Some(UiAction::Permission(PermissionChoice::Deny))
        );
        assert_eq!(
            bindings.resolve(InputContext::Editor, &KeyInput::Ctrl('y')),
            Some(UiAction::Permission(PermissionChoice::AllowOnce))
        );
    }
}

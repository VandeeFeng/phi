/// Where an adapter routes a command; declaration does not grant execution authority.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CommandTarget {
    #[default]
    Handler,
    Prompt,
    Application {
        action: String,
    },
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RegisteredCommand {
    pub name: String,
    pub description: Option<String>,
    pub source: String,
    #[serde(default)]
    pub target: CommandTarget,
    #[serde(default)]
    pub arguments: Option<CommandArguments>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommandArguments {
    pub usage: String,
    #[serde(default)]
    pub values: Vec<CommandArgument>,
    #[serde(default)]
    pub prompt_tail: bool,
}

/// Syntax classification shared by command execution and input adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandArgumentInput<'a> {
    Prompt(&'a str),
    Action { value: &'a str, tail: &'a str },
    PromptAfterSeparator(&'a str),
    ActionPrefix(&'a str),
    Invalid,
}

pub(super) const PROMPT_SEPARATOR: &str = "--";

impl Default for CommandArguments {
    fn default() -> Self {
        Self::new("[arguments]", &[])
    }
}

impl CommandArguments {
    pub fn new(usage: &str, values: &[&str]) -> Self {
        Self {
            usage: usage.into(),
            values: values
                .iter()
                .map(|value| CommandArgument {
                    value: (*value).into(),
                    alias: None,
                })
                .collect(),
            prompt_tail: false,
        }
    }

    pub fn prompt_separator(&self) -> Option<&'static str> {
        (self.prompt_tail && !self.values.is_empty()).then_some(PROMPT_SEPARATOR)
    }

    pub fn classify<'a>(&self, args: &'a str) -> CommandArgumentInput<'a> {
        use CommandArgumentInput::*;

        if self.values.is_empty() {
            return Prompt(args);
        }
        let input = args.trim_start();
        let (value, tail) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        let tail = tail.trim_start();
        if self.prompt_separator() == Some(value) {
            return PromptAfterSeparator(tail);
        }
        if self.values.iter().any(|argument| argument.value == value) {
            if self.prompt_tail || tail.is_empty() {
                return Action { value, tail };
            }
        } else if value == input {
            return ActionPrefix(value);
        }
        Invalid
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CommandArgument {
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ExtensionRegistry {
    commands: Vec<RegisteredCommand>,
    skills: Vec<super::BuiltinSkill>,
}

impl ExtensionRegistry {
    pub fn commands(&self) -> &[RegisteredCommand] {
        &self.commands
    }

    pub fn extend_commands(&mut self, commands: Vec<RegisteredCommand>) {
        self.commands.extend(commands);
    }

    pub(super) fn set_builtin_declarations(
        &mut self,
        config: &crate::config::RuntimeConfig,
    ) -> anyhow::Result<()> {
        let reserved = super::builtin_command_names();
        for command in &self.commands {
            anyhow::ensure!(
                !reserved.contains(&command.name.as_str()),
                "extension command `{}` conflicts with a reserved builtin command",
                command.name
            );
        }
        self.commands
            .extend(super::builtin::adapter_commands(config));
        self.skills = super::builtin_skills(config);
        Ok(())
    }

    pub(super) fn skills(&self) -> &[super::BuiltinSkill] {
        &self.skills
    }
}

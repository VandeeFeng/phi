//! Process arguments, precedence helpers and standalone command/print adapters.
//! Application runtime owns Agent preparation and Session operations; CLI owns entry/exit policy.

pub(crate) mod config;
pub(crate) mod list;
pub(crate) mod print;
pub(crate) mod web;

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use clap::{
    CommandFactory, FromArgMatches, Parser, Subcommand, builder::TypedValueParser, error::ErrorKind,
};
use compact_str::CompactString;
use phi_sdk::lifecycle::UserPromptSubmitSource;
use phi_sdk::transcript::ContextSource;
use phi_sdk::turn::{ImageInput, InjectedContext, TurnPrompt};
use phi_tui::{
    CursorPosition, Frame, InputContext, InputOutcome, KeyInput, MountOptions, RenderArea,
    RenderContext, RuntimeEvent, StyledLine, TerminalGuard, Theme, ThemeColor, TuiRenderer,
    TuiRuntime, Widget,
};

use crate::config::Settings;
use crate::interactive::{
    ResumePickerAction, UiPickerState, handle_resume_picker_input, render_resume_picker,
    resume_picker_from_summaries, resume_search_cursor,
};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "phi",
    version,
    about = "Phi Coding Agent",
    disable_help_subcommand = true,
    args_conflicts_with_subcommands = true,
    override_usage = "phi [OPTIONS] [--] [MESSAGE]...\n       phi <COMMAND> [OPTIONS]",
    styles = clap::builder::Styles::styled()
        .header(clap::builder::styling::Style::new().bold())
        .usage(clap::builder::styling::Style::new().bold()),
    after_help = concat!(
        "\x1b[1mExamples:\x1b[0m\n  # Interactive mode\n  phi\n\n  # Start with a prompt\n  phi \"Explain this repository\"\n\n  # Start with an existing Agent definition\n  phi --agent reviewer \"Review the staged changes\"\n\n  # Attach a text file and an image\n  phi @prompt.md @image.png \"Does the screenshot match the notes?\"\n\n  # Print a response and exit\n  phi -p \"Summarize this repository\"\n\n  # Allow only specific tools\n  phi --tools read,grep,glob -p \"Review the code in src/\"\n\n  # Exclude specific tools\n  phi --exclude-tools bash,edit \"Review this design\"\n\n  # Set the startup thinking level\n  phi --thinking high \"Analyze the trade-offs of this design\"\n\n  # Prompt beginning with a dash\n  phi -p -- \"- Summarize these points\"\n\n  # Continue the most recent session\n  phi --continue\n\n  # Start a named session\n  phi --name \"Review phi staged files\"\n\n  # Machine control over stdin/stdout\n  phi --rpc\n\n",
        "\x1b[1mEnvironment Variables:\x1b[0m\n",
        "  PHI_AGENTS_DIR       Custom Agent definitions directory (overridden by --agents-dir)\n",
        "  PHI_AUTH_DIR         Provider auth directory (default: <config dir>/auth)\n",
        "  PHI_CLEAR_ON_SHRINK  Full redraw when TUI content shrinks (default: 0; 1 = force a full redraw; 0 = don't force a redraw)\n",
        "  PHI_CONFIG_DIR       Global config directory (default: ~/.phi; overridden by --config-dir)\n",
        "  PHI_GATEWAY_DIR      Gateway directory (default: <config dir>/gateway)\n",
        "  PHI_GLOB_HIDDEN      Hidden files in glob results (default: 1; 1 = include; 0 = exclude)\n",
        "  PHI_GLOB_NO_IGNORE   Ignore rules for glob searches (default: 0; 1 = bypass; 0 = respect)\n",
        "  PHI_HYPERLINKS       OSC 8 hyperlinks (default: unset, auto-detect; 1 = enable; 0 = disable)\n",
        "  PHI_OFFLINE          Disable online model discovery and updates: 1/true/yes/on\n",
        "  PHI_SESSION_DIR      Session storage root (default: <config dir>/projects; overridden by --session-dir)",
    )
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    #[arg(
        long,
        global = true,
        value_name = "dir",
        help = "Global config directory for settings, auth, and resources (overrides PHI_CONFIG_DIR)"
    )]
    pub(crate) config_dir: Option<PathBuf>,

    #[arg(
        long,
        value_name = "name",
        conflicts_with_all = ["resume", "continue_session", "session", "rpc", "web", "gateway"],
        help = "Start a new local session as a named agent"
    )]
    pub agent: Option<String>,

    #[arg(
        long,
        global = true,
        value_name = "dir",
        env = "PHI_AGENTS_DIR",
        hide_env = true,
        help = "Load custom Agent definitions only from this directory (overrides PHI_AGENTS_DIR)"
    )]
    pub(crate) agents_dir: Option<PathBuf>,

    #[arg(
        long = "provider",
        value_name = "name",
        help = "API provider (requires --model)"
    )]
    pub provider: Option<String>,

    #[arg(
        long = "model",
        value_name = "pattern",
        help = "Model ID or name substring, optionally provider/model and :thinking"
    )]
    pub model: Option<String>,

    #[arg(
        long = "switch",
        value_name = "name|alias",
        value_parser = clap::builder::NonEmptyStringValueParser::new(),
        conflicts_with_all = ["no_switch", "rpc", "web", "gateway"],
        help = "Select a startup switch by name or alias (default: default)"
    )]
    switch: Option<String>,

    #[arg(
        long,
        conflicts_with_all = ["rpc", "web", "gateway"],
        help = "Skip the startup switch and use settings defaults"
    )]
    no_switch: bool,

    #[arg(
        long = "api-key",
        value_name = "key",
        help = "API key for the provider (WARNING: visible to other users via ps/htop; prefer env vars)"
    )]
    pub api_key: Option<String>,

    #[arg(
        long,
        conflicts_with_all = ["print", "resume", "continue_session", "session", "name", "no_session", "message"],
        help = "Run machine-control protocol over stdin/stdout"
    )]
    pub rpc: bool,

    #[arg(
        long,
        conflicts_with_all = ["rpc", "print", "resume", "continue_session", "session", "message"],
        help = "Open the running local gateway's web page (start with 'phi gateway')"
    )]
    pub web: bool,

    #[arg(long, conflicts_with_all = ["local", "web", "rpc", "print", "message", "provider", "model", "name", "no_session", "resume", "continue_session"], help = "Open the TUI as a client of the local gateway")]
    pub gateway: bool,

    #[arg(long, conflicts_with_all = ["gateway", "web", "rpc", "print"], help = "Run the independent local TUI (default)")]
    pub local: bool,

    #[arg(short = 'p', long = "print", help = "Print response and exit")]
    pub print: bool,

    #[arg(short = 'c', long = "continue", help = "Continue most recent session")]
    pub continue_session: bool,

    #[arg(short = 'r', long = "resume", help = "Browse and select a session")]
    pub resume: bool,

    #[arg(
        long = "session",
        value_name = "path|id",
        help = "Use specific session file or ID in standalone mode"
    )]
    pub session: Option<String>,

    #[arg(
        long,
        global = true,
        value_name = "dir",
        help = "Session storage and lookup root (overrides PHI_SESSION_DIR)"
    )]
    pub(crate) session_dir: Option<PathBuf>,

    #[arg(long = "no-session", help = "Ephemeral mode, do not save")]
    pub no_session: bool,

    #[arg(
        long = "name",
        value_name = "name",
        conflicts_with_all = ["continue_session", "resume", "session"],
        help = "Name the new session"
    )]
    pub name: Option<String>,

    #[arg(
        long,
        value_delimiter = ',',
        value_name = "patterns",
        help = "Scope model choices to comma-separated patterns"
    )]
    pub models: Vec<String>,

    #[arg(
        long = "max-tokens",
        value_name = "count",
        help = "Maximum tokens in response"
    )]
    pub max_tokens: Option<u64>,

    #[arg(
        long = "temperature",
        value_name = "number",
        help = "Model temperature (0.0 to 2.0)"
    )]
    pub temperature: Option<f64>,

    #[arg(long = "no-tools", help = "Disable all tools")]
    pub no_tools: bool,

    #[arg(short = 't', long, value_name = "tools", value_delimiter = ',', allow_hyphen_values = true, value_parser = ToolEntryParser, help = "Allow only listed names or '*' patterns, or modify defaults with +name/-name (do not mix)")]
    tools: Vec<String>,

    #[arg(long, value_name = "patterns", value_delimiter = ',', value_parser = tool_filter_parser(), help = "Exclude these comma-separated tool names or '*' patterns")]
    pub exclude_tools: Vec<String>,

    #[arg(
        long,
        value_name = "level",
        help = "Set startup thinking: off, minimal, low, medium, high, xhigh, max"
    )]
    thinking: Option<String>,

    #[arg(
        long = "codemode",
        help = "Enable governed JavaScript tool composition"
    )]
    pub codemode: bool,

    #[arg(
        long,
        help = "Enable Workflow tools and prefer scripted orchestration for complex tasks"
    )]
    pub workflow: bool,

    #[arg(
        long = "no-context-files",
        short = 'n',
        help = "Disable global and project AGENTS.md/CLAUDE.md loading"
    )]
    pub no_context_files: bool,

    #[arg(
        long = "permission-mode",
        value_name = "mode",
        help = "User authorization: ask, allow, deny or yolo"
    )]
    pub permission_mode: Option<phi_sdk::permission::PermissionMode>,

    #[arg(
        long = "yolo",
        conflicts_with = "permission_mode",
        help = "Bypass user permission rules; capability and security checks still apply"
    )]
    pub yolo: bool,

    #[arg(long = "sandbox", help = "Force-enable the bubblewrap (bwrap) sandbox")]
    pub sandbox: bool,

    #[arg(
        long,
        value_name = "path",
        help = "Append diagnostic logs to a file (level: RUST_LOG; never shown in conversation)"
    )]
    pub log_file: Option<std::path::PathBuf>,

    #[arg(hide = true)]
    pub message: Vec<String>,
}

#[derive(Clone)]
struct ToolEntryParser;

impl TypedValueParser for ToolEntryParser {
    type Value = String;

    fn parse_ref(
        &self,
        command: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> clap::error::Result<String> {
        let entry = tool_filter_parser().parse_ref(command, arg, value)?;
        // Clap also accepts flags as values when allowing `-Name`.
        if let Some(name) = entry.strip_prefix('-')
            && (name.starts_with('-')
                || name.chars().next().is_some_and(|short| {
                    command
                        .get_arguments()
                        .any(|arg| arg.get_short() == Some(short))
                }))
        {
            return Err(clap::Error::raw(
                ErrorKind::ValueValidation,
                format!("--tools requires a value, not an option: {entry}"),
            ));
        }
        if let Some(name) = entry.strip_prefix(['+', '-'])
            && (name.is_empty() || is_tool_modifier(name) || name.contains('*'))
        {
            return Err(clap::Error::raw(
                ErrorKind::ValueValidation,
                "--tools +name/-name entries require exact registered tool names",
            ));
        }
        Ok(entry)
    }
}

fn is_tool_modifier(entry: &str) -> bool {
    entry.starts_with(['+', '-'])
}

impl Cli {
    pub(crate) fn apply_tool_filters(&self, config: &mut phi_sdk::config::RuntimeConfig) {
        if let Some(first) = self.tools.first() {
            if is_tool_modifier(first) {
                config.default_tools = Some(phi_sdk::config::RuntimeConfig::resolve_default_tools(
                    config.default_tools.as_deref(),
                    &self.tools,
                ));
            } else {
                config.selected_tools = Some(self.tools.clone());
            }
        }
        if !self.exclude_tools.is_empty() {
            config.excluded_tools.clone_from(&self.exclude_tools);
        }
    }
}

pub(crate) fn parse() -> anyhow::Result<Cli> {
    let mut command = command_with_help();
    let cli = parse_cli(&mut command, std::env::args_os())
        .unwrap_or_else(|error| error.format(&mut command).exit());
    if let Some(provider) = &cli.provider
        && cli.model.is_none()
    {
        anyhow::bail!(
            "--provider requires --model (for example: --provider {} --model <pattern>)",
            provider.escape_debug()
        );
    }
    Ok(cli)
}

fn parse_cli(
    command: &mut clap::Command,
    args: impl IntoIterator<Item = impl Into<std::ffi::OsString> + Clone>,
) -> clap::error::Result<Cli> {
    let mut matches = command.try_get_matches_from_mut(args)?;
    let cli = Cli::from_arg_matches_mut(&mut matches)?;
    if let Some(first) = cli.tools.first()
        && cli
            .tools
            .iter()
            .any(|entry| is_tool_modifier(entry) != is_tool_modifier(first))
    {
        return Err(clap::Error::raw(
            ErrorKind::ValueValidation,
            "--tools cannot mix tool names or patterns with +name/-name entries",
        ));
    }
    Ok(cli)
}

fn command_with_help() -> clap::Command {
    let mut command = Cli::command();
    command.build();
    let options: Vec<_> = command
        .get_arguments()
        .filter(|arg| !arg.is_hide_set())
        .filter_map(|arg| {
            let mut label = format!("--{}", arg.get_long()?);
            if let Some(short) = arg.get_short() {
                label.push_str(&format!(", -{short}"));
            }
            if arg.get_action().takes_values()
                && let Some(values) = arg.get_value_names()
            {
                for value in values {
                    label.push_str(&format!(" <{value}>"));
                }
            }
            Some((label, arg.get_help()))
        })
        .collect();
    let width = options
        .iter()
        .map(|(label, _)| label.len())
        .max()
        .unwrap_or(0);
    let rows: String = options
        .into_iter()
        .map(|(label, help)| {
            let help = help.map(ToString::to_string).unwrap_or_default();
            format!("  {label:width$}  {help}\n")
        })
        .collect();
    command.help_template(format!(
        "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n\x1b[1mCommands:\x1b[0m\n{{subcommands}}\n\n\x1b[1mOptions:\x1b[0m\n{}{{after-help}}",
        rows.trim_end(),
    ))
}

#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Configure skills, prompts, Lua and built-in extensions.
    Config {
        #[arg(long, help = "Start with project resource overrides")]
        local: bool,
        #[arg(
            long,
            conflicts_with = "local",
            help = "Print the keybindings JSON Schema"
        )]
        keybindings_schema: bool,
    },
    /// List recent saved Sessions in the current working directory.
    List,
    /// Run the local gateway without opening a browser.
    Gateway {
        #[arg(long, help = "Loopback listen port; 0 selects an available port")]
        port: Option<u16>,
        #[command(subcommand)]
        action: Option<GatewayCommand>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum GatewayCommand {
    /// Show local gateway reachability.
    Status,
    /// Stop the gateway and finalize its Sessions.
    Stop,
    /// Reveal the pairing entry token in an interactive terminal.
    Token,
    /// Review and manage paired browser devices.
    Devices {
        #[command(subcommand)]
        action: DeviceCommand,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum DeviceCommand {
    /// List pending requests and approved devices.
    List,
    /// Approve a request by ID, or the only pending request.
    Approve { request_id: Option<String> },
    /// Reject one exact pending request.
    Reject { request_id: String },
    /// Revoke a device by ID, or the only approved device.
    Revoke { device_id: Option<String> },
}

fn tool_filter_parser() -> impl TypedValueParser<Value = String> {
    clap::builder::StringValueParser::new().map(|value| value.trim().to_owned())
}

const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

pub(crate) fn prepare_cli_turn(
    arguments: &[String],
    startup_dir: &Path,
    source: UserPromptSubmitSource,
) -> anyhow::Result<TurnPrompt> {
    let mut remaining = MAX_ATTACHMENT_BYTES;
    let mut words = Vec::new();
    let mut images = Vec::new();
    let mut injected_context = Vec::new();
    for argument in arguments {
        let Some(path) = argument.strip_prefix('@') else {
            words.push(argument.as_str());
            continue;
        };
        let (path, bytes) = read_attachment(path, startup_dir, remaining)
            .with_context(|| format!("cannot attach {argument:?}"))?;
        remaining -= bytes.len();
        if bytes.is_empty() {
            continue;
        }
        if let Some(image) = ImageInput::from_bytes(&bytes)
            .with_context(|| format!("invalid image attachment: {path:?}"))?
        {
            images.push(image);
        } else {
            let text = std::str::from_utf8(&bytes)
                .ok()
                .filter(|text| !text.contains('\0'))
                .with_context(|| {
                    format!("attachment is not UTF-8 text or a supported image: {path:?}")
                })?;
            let text = text.strip_prefix('\u{feff}').unwrap_or(text);
            injected_context.push(InjectedContext {
                source: ContextSource::FileMention,
                content: format!("File: {}\n\n{text}", path.display()),
            });
        }
    }
    Ok(TurnPrompt {
        prompt: words.join(" "),
        source,
        injected_context,
        images,
        tool_policy: Default::default(),
    })
}

fn read_attachment(
    path: &str,
    startup_dir: &Path,
    remaining: usize,
) -> anyhow::Result<(PathBuf, Vec<u8>)> {
    ensure!(!path.is_empty(), "missing attachment path");
    ensure!(
        !path.contains(char::is_control),
        "attachment path contains a control character"
    );
    let path = startup_dir.join(phi_sdk::workspace::expand_home_path(path));
    let resolved = crate::security::FileProtection::current().resolve(&path)?;
    let metadata = resolved.metadata()?;
    ensure!(metadata.is_file(), "attachment is not a regular file");
    ensure!(
        metadata.len() <= remaining as u64,
        "attachments exceed the {MAX_ATTACHMENT_BYTES} byte total limit"
    );
    let mut bytes = Vec::new();
    File::open(&resolved)?
        .take(remaining as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= remaining,
        "attachments exceed the {MAX_ATTACHMENT_BYTES} byte total limit"
    );
    Ok((path, bytes))
}

const SCREEN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

fn screen_input_timeout<A>(runtime: &TuiRuntime<A>) -> std::time::Duration {
    if runtime.render_due() {
        return std::time::Duration::ZERO;
    }
    runtime
        .render_wait_duration()
        .unwrap_or(SCREEN_POLL_INTERVAL)
        .min(SCREEN_POLL_INTERVAL)
}

pub(crate) enum StartupSwitch<'a> {
    Default,
    Named(&'a str),
    Skip,
}

impl Cli {
    pub(crate) fn startup_switch(&self) -> StartupSwitch<'_> {
        match self.switch.as_deref() {
            Some(name) => StartupSwitch::Named(name),
            None if self.no_switch => StartupSwitch::Skip,
            None => StartupSwitch::Default,
        }
    }

    pub(crate) fn thinking_level(&self) -> Option<phi_sdk::models::ThinkingLevel> {
        self.thinking
            .as_deref()
            .and_then(phi_sdk::models::ThinkingLevel::parse)
    }

    pub(crate) fn thinking_warning(&self) -> Option<String> {
        let value = self.thinking.as_deref()?;
        self.thinking_level().is_none().then(|| {
            format!("Invalid thinking level {value:?}. Valid values: off, minimal, low, medium, high, xhigh, max")
        })
    }

    pub fn resolve_model(&self, settings: &Settings) -> CompactString {
        self.model
            .as_deref()
            .or(settings.default_model())
            .map(CompactString::new)
            .unwrap_or_default()
    }

    pub fn resolve_provider(&self, settings: &Settings) -> CompactString {
        self.provider
            .as_deref()
            .or(settings.default_provider())
            .map(CompactString::new)
            .unwrap_or_default()
    }

    pub fn startup_warning(
        &self,
        catalog: &phi_sdk::models::ModelCatalog,
        provider: &str,
        model: &str,
    ) -> Option<String> {
        let runtime_config = phi_sdk::config::RuntimeConfig {
            custom_providers: catalog.custom_providers().into_iter().collect(),
            ..Default::default()
        };
        let mut missing = Vec::new();
        if provider.is_empty() {
            missing.push("provider");
        }
        if model.is_empty() {
            missing.push("model");
        }
        if self.api_key.is_none()
            && !phi_sdk::providers::api_key_available(provider, &runtime_config)
        {
            missing.push("api key");
        }
        (!missing.is_empty()).then(|| format!("missing config: {}", missing.join(", ")))
    }

    pub fn resolve_max_tokens(&self, settings: &Settings) -> Option<u64> {
        self.max_tokens.or(settings.max_tokens)
    }

    pub fn resolve_no_context_files(&self, settings: &Settings) -> bool {
        self.no_context_files || settings.no_context_files.unwrap_or(false)
    }

    pub(crate) fn resolve_permission_mode(
        &self,
        configured: phi_sdk::permission::PermissionMode,
    ) -> phi_sdk::permission::PermissionMode {
        if self.yolo {
            phi_sdk::permission::PermissionMode::Yolo
        } else {
            self.permission_mode.unwrap_or(configured)
        }
    }

    pub fn resolve_no_tools(&self, settings: &Settings) -> bool {
        self.no_tools || settings.no_tools.unwrap_or(false)
    }

    pub fn resolve_sandbox(&self, settings: &Settings) -> bool {
        self.sandbox || settings.sandbox_enabled()
    }
}

fn load_resume_picker(startup_dir: &std::path::Path) -> anyhow::Result<UiPickerState> {
    let summaries = crate::runtime::SessionManager::discover(startup_dir, "")?;
    Ok(resume_picker_from_summaries(&summaries, ""))
}

pub fn select_session(startup_dir: &std::path::Path) -> anyhow::Result<Option<String>> {
    let picker = load_resume_picker(startup_dir)?;
    if picker.items.is_empty() {
        return Ok(None);
    }

    select_session_id(startup_dir, picker)
}

fn select_session_id(
    startup_dir: &std::path::Path,
    picker: UiPickerState,
) -> anyhow::Result<Option<String>> {
    let _guard = TerminalGuard::enter()?;
    let mut renderer = TuiRenderer::new(Theme::default());
    let mut runtime = TuiRuntime::new();
    let handle = runtime.mount_widget(
        ResumeScreen {
            picker,
            confirming_delete: None,
        },
        MountOptions::after_root(InputContext::Picker).focused(),
    );

    loop {
        runtime.render_if_requested(&mut renderer, &Frame::default(), &Theme::default())?;
        let RuntimeEvent::Key(key) =
            runtime.poll_event_with_timeout(screen_input_timeout(&runtime))?
        else {
            continue;
        };
        let InputOutcome::Action(action) = runtime.dispatch_key(key) else {
            continue;
        };
        match action {
            ResumePickerAction::None => {}
            ResumePickerAction::Selected(value) => {
                renderer.finish()?;
                return Ok(resume_id(&value).map(ToString::to_string));
            }
            ResumePickerAction::Cancelled => {
                renderer.finish()?;
                return Ok(None);
            }
            ResumePickerAction::Delete(value) => {
                let Some(id) = resume_id(&value) else {
                    continue;
                };
                crate::runtime::SessionManager::delete(id)?;
                let picker = load_resume_picker(startup_dir)?;
                let empty = picker.items.is_empty();
                runtime.update_widget(handle, |screen| {
                    screen.picker = picker;
                    screen.confirming_delete = None;
                });
                if empty {
                    renderer.finish()?;
                    return Ok(None);
                }
            }
        }
    }
}

fn resume_id(value: &str) -> Option<&str> {
    value.strip_prefix("resume:")
}

struct ResumeScreen {
    picker: UiPickerState,
    confirming_delete: Option<String>,
}

impl Widget for ResumeScreen {
    type Action = ResumePickerAction;

    fn render(&self, context: &RenderContext<'_>) -> Vec<StyledLine> {
        let mut lines = vec![StyledLine::new("", ThemeColor::Default)];
        lines.extend(render_resume_picker(&self.picker, context));
        lines.push(StyledLine::new("", ThemeColor::Default));
        lines
    }

    fn cursor(&self, area: RenderArea) -> Option<CursorPosition> {
        let cursor = resume_search_cursor(&self.picker, area.width)?;
        Some(CursorPosition {
            row: cursor.row + 1,
            col: cursor.col,
        })
    }

    fn handle_input(&mut self, key: &KeyInput) -> InputOutcome<Self::Action> {
        match handle_resume_picker_input(&mut self.picker, &mut self.confirming_delete, key) {
            ResumePickerAction::None if matches!(key, KeyInput::None) => InputOutcome::Ignored,
            ResumePickerAction::None => InputOutcome::Consumed,
            action => InputOutcome::Action(action),
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{
        Cli, Command, DeviceCommand, GatewayCommand, Settings, UserPromptSubmitSource,
        command_with_help, parse_cli, prepare_cli_turn,
    };
    use crate::config::SandboxConfig;

    #[test]
    fn startup_switch_flags_reject_conflicts() {
        for args in [
            &["--switch", "review", "--no-switch"][..],
            &["--switch", "review", "--rpc"],
            &["--no-switch", "--gateway"],
        ] {
            let error =
                Cli::try_parse_from(["phi"].into_iter().chain(args.iter().copied())).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn agent_requires_new_session() {
        for args in [
            &["--continue"][..],
            &["--resume"],
            &["--session", "saved"],
            &["--rpc"],
            &["--web"],
            &["--gateway"],
        ] {
            let error = Cli::try_parse_from(
                ["phi", "--agent", "reviewer"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
            .unwrap_err();
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{args:?}"
            );
        }
        assert!(Cli::try_parse_from(["phi", "list", "--agent", "reviewer"]).is_err());
    }

    #[test]
    fn cli_attachments_reject_missing_files_and_directories() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        for path in ["@missing", "@."] {
            let error =
                prepare_cli_turn(&[path.into()], root.path(), UserPromptSubmitSource::Print)
                    .unwrap_err();
            assert!(error.to_string().contains(path));
        }
    }

    #[test]
    fn cli_attachments_allow_project_phi_files() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let project_config = root.path().join(".phi");
        std::fs::create_dir(&project_config).unwrap();
        std::fs::write(project_config.join("notes.md"), "project notes").unwrap();
        let turn = prepare_cli_turn(
            &["@.phi/notes.md".into()],
            root.path(),
            UserPromptSubmitSource::Print,
        )
        .unwrap();
        assert!(turn.injected_context[0].content.ends_with("project notes"));
    }

    #[cfg(unix)]
    #[test]
    fn cli_attachments_reject_protected_symlink_targets() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let protected = root.path().join(".env");
        std::fs::File::create(&protected).unwrap();
        std::os::unix::fs::symlink(protected, root.path().join("attachment.txt")).unwrap();
        let error = prepare_cli_turn(
            &["@attachment.txt".into()],
            root.path(),
            UserPromptSubmitSource::Print,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("protected file cannot be attached"));
    }

    #[test]
    fn permission_mode_resolves_cli_before_settings() {
        use phi_sdk::permission::PermissionMode;
        let configured = PermissionMode::Yolo;
        assert_eq!(
            Cli::parse_from(["phi"]).resolve_permission_mode(configured),
            configured
        );
        for mode in ["ask", "allow", "deny", "yolo"] {
            let cli = Cli::parse_from(["phi", "--permission-mode", mode]);
            assert_eq!(cli.resolve_permission_mode(configured).to_string(), mode);
        }
        assert_eq!(
            Cli::parse_from(["phi", "--yolo"]).resolve_permission_mode(PermissionMode::Ask),
            PermissionMode::Yolo
        );
        assert!(Cli::try_parse_from(["phi", "--permission-mode", "invalid"]).is_err());
        assert!(Cli::try_parse_from(["phi", "--yolo", "--permission-mode", "ask"]).is_err());
    }

    #[test]
    fn mounted_resume_screen_keeps_delete_confirmation_until_controller_success() {
        use phi_tui::{
            Frame, InputContext, InputOutcome, KeyInput, MountOptions, RenderArea, SelectItem,
            Theme, TuiRuntime,
        };
        let mut runtime = TuiRuntime::new();
        let handle = runtime.mount_widget(
            super::ResumeScreen {
                picker: super::UiPickerState::with_kind(
                    super::resume_picker_from_summaries(&[], "").kind,
                    "resume",
                    vec![SelectItem::new("resume:id", "saved")],
                ),
                confirming_delete: None,
            },
            MountOptions::after_root(InputContext::Picker).focused(),
        );
        runtime.dispatch_key(KeyInput::Ctrl('d'));
        assert_eq!(
            runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(super::ResumePickerAction::Delete("resume:id".into()))
        );
        assert_eq!(runtime.widget(handle).unwrap().picker.items.len(), 1);
        assert!(runtime.widget(handle).unwrap().confirming_delete.is_some());
        let frame = runtime.compose(
            RenderArea {
                width: 30,
                height: Some(12),
            },
            &Frame::default(),
            &Theme::default(),
        );
        assert!(
            frame
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("delete session?"))
        );
        assert!(
            frame
                .frame
                .lines
                .iter()
                .all(|line| phi_tui::text::display_width(&line.text) <= 30)
        );
        assert_eq!(runtime.dispatch_key(KeyInput::Esc), InputOutcome::Consumed);
        let screen = runtime.widget(handle).unwrap();
        assert!(screen.confirming_delete.is_none());
        assert_eq!(
            screen.picker.title,
            super::resume_picker_from_summaries(&[], "").title
        );
        assert_eq!(
            runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(super::ResumePickerAction::Selected("resume:id".into()))
        );
        assert_eq!(
            runtime.dispatch_key(KeyInput::Esc),
            InputOutcome::Action(super::ResumePickerAction::Cancelled)
        );
    }

    #[test]
    fn rpc_mode_accepts_runtime_options_and_rejects_other_entry_modes() {
        let rpc = Cli::try_parse_from(["phi", "--rpc", "--model", "test", "--yolo", "--workflow"])
            .unwrap();
        assert!(rpc.workflow);
        assert!(rpc.command.is_none());
        assert_eq!(rpc.model.as_deref(), Some("test"));
        for arguments in [
            vec!["phi", "--rpc", "--print"],
            vec!["phi", "--rpc", "--resume"],
            vec!["phi", "--rpc", "--continue"],
            vec!["phi", "--rpc", "--session", "id"],
            vec!["phi", "--rpc", "--name", "name"],
            vec!["phi", "--rpc", "--no-session"],
            vec!["phi", "--rpc", "prompt"],
            vec!["phi", "--rpc", "config"],
            vec!["phi", "--rpc", "list"],
        ] {
            assert!(Cli::try_parse_from(&arguments).is_err(), "{arguments:?}");
        }
    }

    #[test]
    fn gateway_is_a_subcommand_without_legacy_aliases() {
        assert!(matches!(
            Cli::parse_from(["phi", "gateway"]).command,
            Some(Command::Gateway { .. })
        ));
        for arguments in [
            vec!["phi", "remote"],
            vec!["phi", "--remote"],
            vec!["phi", "--gateway", "--local"],
            vec!["phi", "--view"],
            vec!["phi", "--rpc", "gateway"],
            vec!["phi", "--web", "gateway"],
            vec!["phi", "gateway", "--managed"],
        ] {
            let parsed = Cli::try_parse_from(&arguments);
            if arguments == ["phi", "remote"] {
                assert!(parsed.is_ok_and(|cli| cli.command.is_none()));
            } else {
                assert!(parsed.is_err(), "{arguments:?}");
            }
        }
    }

    #[test]
    fn gateway_access_selects_a_hosted_session_without_remote_endpoints() {
        let cli = Cli::parse_from(["phi", "--gateway", "--session", "hosted-id"]);
        assert!(cli.gateway);
        assert_eq!(cli.session.as_deref(), Some("hosted-id"));
        assert!(matches!(
            Cli::parse_from(["phi", "gateway", "--port", "0"]).command,
            Some(Command::Gateway {
                port: Some(0),
                action: None
            })
        ));
        for args in [
            vec!["phi", "--gateway", "--url", "http://other-host"],
            vec!["phi", "--gateway", "--token", "secret"],
            vec!["phi", "--gateway", "--resume"],
            vec!["phi", "--gateway", "--continue"],
            vec!["phi", "--gateway", "--model", "other"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn web_mode_accepts_runtime_options_but_not_other_entries() {
        let cli = Cli::try_parse_from([
            "phi",
            "--web",
            "--model",
            "test",
            "--no-session",
            "--name",
            "browser",
        ])
        .unwrap();
        assert!(cli.web);
        assert!(cli.no_session);
        for args in [
            vec!["phi", "--web", "--rpc"],
            vec!["phi", "--web", "--print"],
            vec!["phi", "--web", "--resume"],
            vec!["phi", "--web", "--continue"],
            vec!["phi", "--web", "--session", "id"],
            vec!["phi", "--web", "prompt"],
            vec!["phi", "--web", "config"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn unknown_options_are_rejected() {
        for flag in [
            "--unknown-phi-option",
            "--loop",
            "--loop-prompt",
            "--loop-plan",
            "--loop-max",
            "--loop-run",
        ] {
            let error = Cli::try_parse_from(["phi", "--print", flag]).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn retired_hosting_entries_have_no_command_or_flag_aliases() {
        for name in ["serve", "attach", "dashboard", "control"] {
            let input = Cli::try_parse_from(["phi", name]).unwrap();
            assert!(input.command.is_none());
            assert_eq!(input.message, [name]);
        }
        for flag in ["--stdio", "--address", "--agent"] {
            assert!(Cli::try_parse_from(["phi", flag]).is_err());
        }
    }

    #[test]
    fn help_shows_prompt_and_command_usage_without_arguments_section() {
        let rendered = command_with_help().render_long_help();
        let help = rendered.to_string();
        assert!(help.contains("phi [OPTIONS] [--] [MESSAGE]..."));
        assert!(help.contains("phi <COMMAND> [OPTIONS]"));
        assert!(help.contains("Commands:\n"));
        assert!(help.contains("Options:\n"));
        assert!(help.contains("Open the running local gateway's web page"));
        assert!(!help.contains("Arguments:"));
        assert!(help.contains("phi @prompt.md @image.png"));
        assert!(help.contains("phi --rpc\n\nEnvironment Variables:\n"));
        assert!(
            rendered
                .ansi()
                .to_string()
                .contains("\x1b[1mEnvironment Variables:\x1b[0m")
        );
        let (options, environment) = help.split_once("Environment Variables:\n").unwrap();
        for (flag, variable) in [
            ("--agents-dir", "PHI_AGENTS_DIR"),
            ("--config-dir", "PHI_CONFIG_DIR"),
            ("--session-dir", "PHI_SESSION_DIR"),
        ] {
            assert!(
                options.lines().any(|line| {
                    line.trim_start().starts_with(flag)
                        && line.contains(&format!("overrides {variable}"))
                }),
                "missing {variable} override in {flag} help"
            );
            assert!(
                environment.lines().any(|line| {
                    line.trim_start().starts_with(variable)
                        && line.contains(&format!("overridden by {flag}"))
                }),
                "missing {flag} override in {variable} help"
            );
        }
    }

    #[test]
    fn top_level_help_aligns_option_descriptions() {
        for flag in ["-h", "--help"] {
            let error = command_with_help()
                .try_get_matches_from(["phi", flag])
                .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
            let help = error.to_string();
            let mut columns = [
                ("  --rpc", "Run machine-control"),
                ("  --print, -p", "Print response"),
                ("  --session <path|id>", "Use specific session"),
                ("  --tools, -t <tools>", "Allow only"),
                ("  --help, -h", "Print help"),
            ]
            .into_iter()
            .map(|(label, description)| {
                let row = help.lines().find(|line| line.starts_with(label)).unwrap();
                let column = row.find(description).unwrap();
                assert_eq!(row[..column].trim_end(), label);
                column
            });
            let first = columns.next().unwrap();
            assert!(columns.all(|column| column == first));
        }
    }

    #[test]
    fn cli_tools_does_not_consume_flags() {
        for flag in ["--no-tools", "-p", "-pn", "--help", "--version", "--"] {
            let args = ["phi", "--tools", flag, "--version"];
            let error = parse_cli(&mut command_with_help(), args).unwrap_err();
            assert!(
                error.to_string().contains("requires a value"),
                "{flag}: {error}"
            );
        }
    }

    #[test]
    fn cli_tools_distinguish_allowlists_from_default_modifiers() {
        let mut command = command_with_help();
        let allowed = parse_cli(&mut command, ["phi", "--tools", "Task, B*"]).unwrap();
        let mut config = phi_sdk::config::RuntimeConfig::default();
        allowed.apply_tool_filters(&mut config);
        assert_eq!(config.selected_tools.unwrap(), ["Task", "B*"]);

        let modified = parse_cli(
            &mut command,
            [
                "phi",
                "--tools",
                "-Write,+Agent",
                "-t",
                "+ToolSearch",
                "--print",
            ],
        )
        .unwrap();
        assert!(modified.print);
        let mut config = phi_sdk::config::RuntimeConfig::default();
        modified.apply_tool_filters(&mut config);
        assert!(config.selected_tools.is_none());
        assert_eq!(
            config.default_tools.unwrap(),
            ["Read", "Bash", "Edit", "Agent", "ToolSearch"]
        );
        for args in [
            &["phi", "--tools", "Task,+ToolSearch"][..],
            &["phi", "--tools", "+ToolSearch", "-t", "Task"][..],
        ] {
            let error = parse_cli(&mut command, args).unwrap_err();
            assert!(error.to_string().contains("cannot mix"));
        }
        let error = parse_cli(&mut command, ["phi", "--tools", "-W*"]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("require exact registered tool names")
        );
    }

    #[test]
    fn prompts_and_commands_parse_separately() {
        let prompt = "List all .ts files in src/";
        let print = Cli::parse_from(["phi", "-p", prompt]);
        assert!(print.command.is_none());
        assert_eq!(print.message, [prompt]);
        assert!(print.print);

        assert!(matches!(
            Cli::parse_from(["phi", "list"]).command,
            Some(Command::List)
        ));
        assert_eq!(Cli::parse_from(["phi", "--", "list"]).message, ["list"]);
        assert_eq!(Cli::parse_from(["phi", "help"]).message, ["help"]);
        assert_eq!(
            Cli::try_parse_from(["phi", "--help"]).unwrap_err().kind(),
            clap::error::ErrorKind::DisplayHelp
        );
    }

    #[test]
    fn gateway_approval_accepts_optional_request_id() {
        for request_id in [None, Some("request-id")] {
            let mut arguments = vec!["phi", "gateway", "devices", "approve"];
            arguments.extend(request_id);
            let cli = Cli::try_parse_from(arguments).unwrap();
            let Some(Command::Gateway {
                action:
                    Some(GatewayCommand::Devices {
                        action: DeviceCommand::Approve { request_id: parsed },
                    }),
                ..
            }) = cli.command
            else {
                panic!("expected device approval command");
            };
            assert_eq!(parsed.as_deref(), request_id);
        }
    }

    #[test]
    fn gateway_revocation_accepts_optional_device_id() {
        for device_id in [None, Some("device-id")] {
            let mut arguments = vec!["phi", "gateway", "devices", "revoke"];
            arguments.extend(device_id);
            let cli = Cli::try_parse_from(arguments).unwrap();
            let Some(Command::Gateway {
                action:
                    Some(GatewayCommand::Devices {
                        action: DeviceCommand::Revoke { device_id: parsed },
                    }),
                ..
            }) = cli.command
            else {
                panic!("expected device revocation command");
            };
            assert_eq!(parsed.as_deref(), device_id);
        }
    }

    #[test]
    fn named_session_parses_and_rejects_resume_options() {
        let cli = Cli::parse_from(["phi", "--name", "Review phi staged files"]);
        assert_eq!(cli.name.as_deref(), Some("Review phi staged files"));
        for option in ["--continue", "--resume", "--session"] {
            let mut args = vec!["phi", "--name", "test", option];
            if option == "--session" {
                args.push("existing");
            }
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn startup_warning_uses_catalog_provider_auth() {
        let root =
            std::path::Path::new("/tmp").join(format!("phi-startup-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let models = root.join("models.json");
        std::fs::write(
            &models,
            r#"{"providers":{"catalog-auth":{"api":"openai-codex-responses","baseUrl":"http://localhost/v1","models":{"test":{"contextWindow":128000}}}}}"#,
        ).unwrap();
        let catalog = phi_sdk::models::ModelCatalog::load(phi_sdk::models::ModelCatalogOptions {
            store_path: root.join("store.json"),
            user_paths: vec![models],
            offline: true,
        })
        .unwrap();
        let cli = Cli::parse_from(["phi"]);
        assert!(
            cli.startup_warning(&catalog, "catalog-auth", "test")
                .is_none()
        );
        assert!(
            cli.startup_warning(
                &phi_sdk::models::ModelCatalog::empty(),
                "catalog-auth",
                "test",
            )
            .unwrap()
            .contains("api key")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolves_sandbox_default_and_config_override() {
        let cli = Cli::parse_from(["phi"]);
        assert!(cli.resolve_sandbox(&Settings::default()));

        let settings = Settings {
            sandbox: Some(SandboxConfig {
                enabled: Some(false),
                ..SandboxConfig::default()
            }),
            ..Settings::default()
        };
        assert!(!cli.resolve_sandbox(&settings));
    }
}

use std::time::{Duration, Instant};

use phi_sdk::{agent_instance::BashCompletion, extension::CommandArgumentInput};

use phi_tui::{
    Cursor, Editor, EditorHistoryEntry, InputContext, InputOutcome, KeyBindingResolver, KeyInput,
    MountOptions, NotifyKind, PickerAction, RenderContext, RuntimeEvent, SelectItem, SelectMenu,
    StyledLine, StyledSegment, Theme, ThemeColor, TuiRuntime, Widget, WidgetHandle,
    text::{display_width, pad, truncate},
};

use super::super::commands::shell_command;
use super::super::keybindings::{FILE_MENTIONS, PromptAction, SLASH_MENU, UserKeymap};
use super::super::state::{PickerKind, UiState};
use super::completion::{fuzzy_match, matching_arguments, matching_commands, preferred_highlight};
use super::mentions::complete_mention;
use super::picker::model;
use super::picker::session::{ResumePickerAction, handle_resume_picker_input};
use crate::commands::{
    MODEL_COMMAND_NAME, RESUME_COMMAND_NAME, SlashCommand, SlashCommandSource, split_slash_command,
};
use crate::runtime::attachment::AgentCatalog;

#[derive(Debug, Clone, Default)]
pub(crate) struct ArgumentHintState {
    input: String,
    selected: Option<usize>,
    dismissed: bool,
}

impl ArgumentHintState {
    fn refresh(&mut self, input: &str) {
        if self.input != input {
            self.input = input.into();
            self.selected = None;
            self.dismissed = false;
        }
    }

    fn selection(&self, input: &str) -> Option<usize> {
        (self.input == input).then_some(self.selected).flatten()
    }

    fn is_dismissed(&self, input: &str) -> bool {
        self.input == input && self.dismissed
    }

    fn cycle(&mut self, input: &str, count: usize) {
        let selected = (self.selection(input).unwrap_or(0) + 1) % count;
        self.input = input.into();
        self.selected = Some(selected);
        self.dismissed = false;
    }

    fn dismiss(&mut self, input: &str) {
        self.input = input.into();
        self.selected = None;
        self.dismissed = true;
    }
}

struct ArgumentHint<'a> {
    start: usize,
    query: &'a str,
    usage: &'a str,
    values: Vec<&'a str>,
}

fn argument_hint<'a>(input: &'a str, commands: &'a [SlashCommand]) -> Option<ArgumentHint<'a>> {
    if input.contains(['\n', '\r']) {
        return None;
    }
    let (name, arguments) = split_slash_command(input)?;
    let command = commands.iter().find(|command| command.name == name)?;
    let specification = command.arguments.as_ref()?;
    let prompt_hint = |usage: &'a str| ArgumentHint {
        start: input.len(),
        query: "",
        usage,
        values: Vec::new(),
    };
    if name == MODEL_COMMAND_NAME {
        return arguments
            .trim()
            .is_empty()
            .then(|| prompt_hint(&specification.usage));
    }
    let query = match specification.classify(arguments) {
        CommandArgumentInput::ActionPrefix(query) => query,
        CommandArgumentInput::Prompt(text) if text.trim().is_empty() => {
            return Some(prompt_hint(&specification.usage));
        }
        CommandArgumentInput::Action { tail: "", .. } if specification.prompt_tail => {
            return Some(prompt_hint("[prompt]"));
        }
        CommandArgumentInput::PromptAfterSeparator("") => return Some(prompt_hint("<prompt>")),
        _ => return None,
    };
    let start = input.len() - query.len();
    let mut values: Vec<_> = matching_arguments(&specification.values, query)
        .into_iter()
        .map(|argument| argument.value.as_str())
        .collect();
    if let Some(separator) = specification
        .prompt_separator()
        .filter(|s| s.starts_with(query))
    {
        values.push(separator);
    }
    if !query.is_empty() && values.is_empty() {
        return None;
    }
    Some(ArgumentHint {
        start,
        query,
        usage: &specification.usage,
        values,
    })
}

impl ArgumentHint<'_> {
    fn text(&self, selected: Option<usize>) -> String {
        if self.values.is_empty() {
            self.usage.to_string()
        } else {
            let text = hint_text(&self.values, selected);
            if self.query.is_empty() {
                text
            } else if self.values.len() > 1 && selected.is_none() {
                format!(" {text}")
            } else {
                text.strip_prefix(self.query)
                    .map(String::from)
                    .unwrap_or_else(|| format!(" [{text}]"))
            }
        }
    }
}

fn hint_text(values: &[&str], selected: Option<usize>) -> String {
    match values {
        [] => String::new(),
        [value] => (*value).into(),
        _ => match selected {
            Some(selected) => values[selected % values.len()].into(),
            None => format!("[{}]", values.join(" | ")),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryPrompt {
    pub user_prompt: String,
    pub injected_context: Vec<phi_sdk::turn::InjectedContext>,
    pub images: Vec<phi_sdk::turn::ImageInput>,
    pub tool_policy: phi_sdk::turn::TurnToolPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputSurfaceKind {
    Editor,
    SlashMenu,
    FileMentions,
    Picker,
    Subagent,
}

#[derive(Debug, Clone)]
pub(crate) struct InputSurface {
    kind: InputSurfaceKind,
    bound_keys: Vec<KeyInput>,
}

impl Widget for InputSurface {
    type Action = UiAction;

    fn render(&self, _context: &RenderContext<'_>) -> Vec<StyledLine> {
        Vec::new()
    }

    fn handle_input(&mut self, key: &KeyInput) -> InputOutcome<Self::Action> {
        if self.bound_keys.contains(key) {
            return InputOutcome::Ignored;
        }
        InputOutcome::Action(UiAction::SurfaceKey {
            surface: self.kind,
            key: key.clone(),
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct InputSurfaceHandle(WidgetHandle<InputSurface>);

impl InputSurfaceHandle {
    pub(crate) fn activate(
        self,
        runtime: &mut TuiRuntime<UiAction>,
        kind: InputSurfaceKind,
        context: InputContext,
    ) {
        let bound_keys: Vec<_> = runtime
            .key_bindings()
            .bindings()
            .iter()
            .filter(|binding| {
                binding.context == context
                    || matches!(kind, InputSurfaceKind::Editor | InputSurfaceKind::SlashMenu)
                        && binding.context == InputContext::Global
            })
            .map(|binding| binding.key.clone())
            .collect();
        if runtime
            .widget(self.0)
            .is_some_and(|surface| surface.kind != kind || surface.bound_keys != bound_keys)
        {
            runtime.update_widget(self.0, |surface| {
                surface.kind = kind;
                surface.bound_keys = bound_keys;
            });
        }
        runtime.set_widget_input_context(self.0, context);
        runtime.focus_widget(self.0);
    }
}

pub(crate) fn key_bindings() -> KeyBindingResolver<UiAction> {
    UserKeymap::default().compile().0
}

pub(crate) fn mount_input_surface(runtime: &mut TuiRuntime<UiAction>) -> InputSurfaceHandle {
    InputSurfaceHandle(runtime.mount_widget(
        InputSurface {
            kind: InputSurfaceKind::Editor,
            bound_keys: Vec::new(),
        },
        MountOptions::input(InputContext::Editor).focused(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermissionChoice {
    AllowOnce,
    AllowAlways,
    Deny,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UiAction {
    None,
    Prompt(PromptAction),
    SurfaceKey {
        surface: InputSurfaceKind,
        key: KeyInput,
    },
    Resize,
    PasteClipboard,
    RunExtensionKeybinding(phi_sdk::extension::ExtensionKeybindingId),
    Submit {
        query_prompt: QueryPrompt,
        display: String,
        editor_submission: Option<(EditorHistoryEntry, phi_sdk::turn::SubmissionDispatch)>,
    },
    Pick(String),
    DeletePick(String),
    CycleSwitch(i32),
    AdjustThinkingLevel(i32),
    CycleSwitchField {
        value: String,
        direction: i32,
    },
    SetSwitchAlias {
        switch_name: String,
        alias: String,
    },
    ToggleAllBlocksExpanded,
    ToggleTasks,
    BackgroundRunningBash(BashCompletion),
    CloseBashSelector,
    BackgroundBash {
        owner: String,
        id: String,
        completion: BashCompletion,
    },
    StopBash {
        owner: String,
        id: String,
    },
    OpenBashOutput {
        owner: String,
        id: String,
    },
    OpenTaskOwner(String),
    Permission(PermissionChoice),
    McpElicitationSubmit(Option<serde_json::Value>),
    McpElicitationDecline,
    McpElicitationCancel,
    McpElicitationOpenUrl(String),
    InterruptTurn(String),
    StopShell(String),
    CancelRetry,
    EditQueuedMessages,
    CancelSubagent(String),
    EnterSubagent(String),
    OpenMemoryAnchor(String),
    CloseActiveOverlay,
    Quit,
}

pub(crate) fn handle_terminal_event(
    state: &mut UiState,
    last_ctrl_c: &mut Option<Instant>,
    agents: &AgentCatalog,
    event: RuntimeEvent,
) -> anyhow::Result<UiAction> {
    let key = match event {
        RuntimeEvent::Idle => return Ok(UiAction::None),
        RuntimeEvent::Resize => return Ok(UiAction::Resize),
        RuntimeEvent::TerminalFocus(_) => return Ok(UiAction::None),
        RuntimeEvent::Key(key) => key,
    };
    sync_input_surface(state);
    match state.runtime.dispatch_key(key) {
        InputOutcome::Action(UiAction::SurfaceKey { surface, key }) => {
            route_surface_key(state, surface, key, last_ctrl_c, agents)
        }
        InputOutcome::Action(UiAction::Prompt(action)) => match state.runtime.input_context() {
            InputContext::Editor => {
                route_editor_input(state, PromptInput::Action(action), agents).map(outcome_action)
            }
            SLASH_MENU => {
                route_slash_input(state, PromptInput::Action(action), agents).map(outcome_action)
            }
            FILE_MENTIONS if action == PromptAction::Newline => {
                if state.file_mentions.is_path_menu() {
                    state.file_mentions.close();
                }
                insert_newline(state, agents);
                Ok(UiAction::None)
            }
            _ => Ok(UiAction::None),
        },
        InputOutcome::Action(action) => Ok(action),
        InputOutcome::Consumed | InputOutcome::Ignored => Ok(UiAction::None),
    }
}

fn sync_input_surface(state: &mut UiState) {
    if state
        .active_overlay
        .is_some_and(|handle| state.runtime.is_widget_visible(handle))
    {
        return;
    }
    if state.interaction.is_some() {
        state.activate_interaction();
        return;
    }
    if let Some(handle) = state.bash_selector {
        state.runtime.focus_widget(handle);
        return;
    }
    let kind = if state.picker.is_some() {
        InputSurfaceKind::Picker
    } else if state.file_mentions.is_open() {
        InputSurfaceKind::FileMentions
    } else if slash_menu_open(state) {
        InputSurfaceKind::SlashMenu
    } else {
        InputSurfaceKind::Editor
    };
    let context = surface_context(state, kind);
    state
        .input_surface
        .activate(&mut state.runtime, kind, context);
}

pub(crate) fn surface_context(state: &UiState, surface: InputSurfaceKind) -> InputContext {
    match surface {
        InputSurfaceKind::Editor => InputContext::Editor,
        InputSurfaceKind::SlashMenu => SLASH_MENU,
        InputSurfaceKind::FileMentions => FILE_MENTIONS,
        InputSurfaceKind::Picker => state
            .picker
            .as_ref()
            .map(|picker| picker_context(&picker.kind))
            .unwrap_or(InputContext::Picker),
        InputSurfaceKind::Subagent => InputContext::Transcript,
    }
}

fn picker_context(kind: &PickerKind) -> InputContext {
    match kind {
        PickerKind::Generic => InputContext::custom("picker.generic"),
        PickerKind::Login => InputContext::custom("picker.login"),
        PickerKind::Model => InputContext::custom("picker.model"),
        PickerKind::Resume => InputContext::custom("picker.resume"),
        PickerKind::Rewind => InputContext::custom("picker.rewind"),
        PickerKind::SwitchSelect | PickerKind::RuntimeSwitch => {
            InputContext::custom("picker.switch_select")
        }
        PickerKind::SwitchConfigure => InputContext::custom("picker.switch_configure"),
        PickerKind::SwitchEdit { .. } => InputContext::custom("picker.switch_edit"),
        PickerKind::SwitchName => InputContext::custom("picker.switch_name"),
        PickerKind::SwitchModel { .. } => InputContext::custom("picker.switch_model"),
    }
}

pub(crate) fn parse_input_context(context: &str) -> Option<InputContext> {
    Some(match context {
        "editor" => InputContext::Editor,
        "slash_menu" => SLASH_MENU,
        "file_mentions" => FILE_MENTIONS,
        "picker.generic" => InputContext::custom("picker.generic"),
        "picker.login" => InputContext::custom("picker.login"),
        "picker.model" => InputContext::custom("picker.model"),
        "picker.resume" => InputContext::custom("picker.resume"),
        "picker.rewind" => InputContext::custom("picker.rewind"),
        "picker.switch_select" => InputContext::custom("picker.switch_select"),
        "picker.switch_configure" => InputContext::custom("picker.switch_configure"),
        "picker.switch_edit" => InputContext::custom("picker.switch_edit"),
        "picker.switch_name" => InputContext::custom("picker.switch_name"),
        "picker.switch_model" => InputContext::custom("picker.switch_model"),
        "confirm" => InputContext::Confirm,
        _ => return None,
    })
}

fn route_surface_key(
    state: &mut UiState,
    surface: InputSurfaceKind,
    key: KeyInput,
    last_ctrl_c: &mut Option<Instant>,
    agents: &AgentCatalog,
) -> anyhow::Result<UiAction> {
    state.runtime.request_interactive_render();
    if matches!(
        surface,
        InputSurfaceKind::Editor | InputSurfaceKind::SlashMenu | InputSurfaceKind::FileMentions
    ) {
        if key == KeyInput::Ctrl('v') {
            return Ok(UiAction::PasteClipboard);
        }
        if let Some(action) = handle_clear_text_key(state, &key, last_ctrl_c, agents) {
            return Ok(action);
        }
    }
    if surface == InputSurfaceKind::Editor
        && key == KeyInput::Esc
        && state.file_mentions.awaiting_paths()
    {
        state.file_mentions.close();
        return Ok(UiAction::None);
    }
    let allow_global = match surface {
        InputSurfaceKind::SlashMenu => key != KeyInput::Esc,
        InputSurfaceKind::Editor => input_hint(state).is_none(),
        _ => false,
    };
    if allow_global && let Some(action) = handle_global_key(state, &key, last_ctrl_c) {
        return Ok(action);
    }
    match surface {
        InputSurfaceKind::FileMentions => {
            route_file_mentions(state, key, agents).map(outcome_action)
        }
        InputSurfaceKind::SlashMenu => {
            route_slash_input(state, PromptInput::Key(key), agents).map(outcome_action)
        }
        InputSurfaceKind::Editor => {
            route_editor_input(state, PromptInput::Key(key), agents).map(outcome_action)
        }
        InputSurfaceKind::Picker => Ok(handle_picker_key(state, key)),
        InputSurfaceKind::Subagent => Ok(UiAction::None),
    }
}

fn outcome_action(outcome: InputOutcome<UiAction>) -> UiAction {
    match outcome {
        InputOutcome::Action(action) => action,
        InputOutcome::Consumed | InputOutcome::Ignored => UiAction::None,
    }
}

fn route_file_mentions(
    state: &mut UiState,
    key: KeyInput,
    agents: &AgentCatalog,
) -> anyhow::Result<InputOutcome<UiAction>> {
    if state.file_mentions.is_open() {
        return Ok(InputOutcome::Action(handle_file_mention_key(
            state, key, agents,
        )?));
    }
    Ok(InputOutcome::Ignored)
}

#[derive(PartialEq, Eq)]
enum PromptInput {
    Action(PromptAction),
    Key(KeyInput),
}

fn route_slash_input(
    state: &mut UiState,
    input: PromptInput,
    agents: &AgentCatalog,
) -> anyhow::Result<InputOutcome<UiAction>> {
    if !slash_menu_open(state) {
        return Ok(InputOutcome::Ignored);
    }
    let key = match input {
        PromptInput::Action(action @ (PromptAction::Submit | PromptAction::FollowUp)) => {
            let dispatch = dispatch_for_action(state, action);
            apply_slash_command(state);
            return submit(state, agents, dispatch).map(InputOutcome::Action);
        }
        PromptInput::Action(PromptAction::Newline) => {
            insert_newline(state, agents);
            return Ok(InputOutcome::Action(UiAction::None));
        }
        PromptInput::Key(key) => key,
    };
    match key {
        KeyInput::Up => state.slash_menu.move_up(completion_count(state)),
        KeyInput::Down => state.slash_menu.move_down(completion_count(state)),
        KeyInput::Tab => apply_slash_command(state),
        KeyInput::Esc | KeyInput::Ctrl('c') => state.slash_menu.close(),
        _ => handle_text_key(state, key, agents),
    }
    clamp_slash_selection(state);
    Ok(InputOutcome::Action(UiAction::None))
}

fn route_editor_input(
    state: &mut UiState,
    input: PromptInput,
    agents: &AgentCatalog,
) -> anyhow::Result<InputOutcome<UiAction>> {
    if let Some(hint) = input_hint(state) {
        match input {
            PromptInput::Key(KeyInput::Tab) if !hint.values.is_empty() && hint.query.is_empty() => {
                state
                    .argument_hint
                    .cycle(state.editor.text(), hint.values.len());
                return Ok(InputOutcome::Consumed);
            }
            PromptInput::Key(KeyInput::Tab) | PromptInput::Action(PromptAction::Submit)
                if !hint.values.is_empty()
                    && (input == PromptInput::Key(KeyInput::Tab)
                        || state.argument_hint.selection(state.editor.text()).is_some()
                        || !hint.query.is_empty()) =>
            {
                let selected = state
                    .argument_hint
                    .selection(state.editor.text())
                    .unwrap_or(0)
                    % hint.values.len();
                let separator = if hint.start == state.editor.text().len()
                    && !state.editor.text().ends_with(char::is_whitespace)
                {
                    " "
                } else {
                    ""
                };
                let replacement = format!("{separator}{} ", hint.values[selected]);
                let start = hint.start;
                let end = state.editor.text().len();
                state.editor.replace_range(start..end, &replacement);
                update_completion_menus(state, agents);
                return Ok(InputOutcome::Consumed);
            }
            PromptInput::Key(KeyInput::Esc) => {
                state.argument_hint.dismiss(state.editor.text());
                state.file_mentions.close();
                return Ok(InputOutcome::Consumed);
            }
            _ => {}
        }
    }
    if state.file_mentions.has_mode_hint(state.editor.text()) {
        state.file_mentions.close();
    }
    let key = match input {
        PromptInput::Action(PromptAction::Newline) => {
            insert_newline(state, agents);
            return Ok(InputOutcome::Action(UiAction::None));
        }
        PromptInput::Action(PromptAction::Submit) if state.editor.pop_if('\\') => {
            state.editor.insert("\n");
            return Ok(InputOutcome::Action(UiAction::None));
        }
        PromptInput::Action(action) => {
            let dispatch = dispatch_for_action(state, action);
            return submit(state, agents, dispatch).map(InputOutcome::Action);
        }
        PromptInput::Key(key) => key,
    };
    match key {
        KeyInput::Tab if shell_command(state.editor.text()).is_none() => {
            if state.file_mentions.open_paths(&state.editor) == 1 {
                apply_completion(state, &key, agents);
            }
        }
        KeyInput::Up => {
            state.editor.move_up();
            update_completion_menus(state, agents);
        }
        KeyInput::Down => {
            state.editor.move_down();
            update_completion_menus(state, agents);
        }
        _ => handle_text_key(state, key, agents),
    }
    clamp_slash_selection(state);
    Ok(InputOutcome::Action(UiAction::None))
}

fn handle_clear_text_key(
    state: &mut UiState,
    key: &KeyInput,
    last_ctrl_c: &mut Option<Instant>,
    agents: &AgentCatalog,
) -> Option<UiAction> {
    if !matches!(key, KeyInput::Ctrl('c')) || state.editor.text().is_empty() {
        return None;
    }
    state.editor.clear();
    *last_ctrl_c = None;
    state.slash_menu.open();
    state.file_mentions.close();
    update_completion_menus(state, agents);
    Some(UiAction::None)
}

fn handle_global_key(
    state: &mut UiState,
    key: &KeyInput,
    last_ctrl_c: &mut Option<Instant>,
) -> Option<UiAction> {
    Some(match key {
        KeyInput::Esc | KeyInput::Ctrl('c') => {
            if let Some(id) = &state.shell_foreground {
                UiAction::StopShell(id.clone())
            } else if *key == KeyInput::Esc && state.conversation.projected_retry().is_some() {
                UiAction::CancelRetry
            } else if let Some(id) = state.conversation.active_turn_id() {
                UiAction::InterruptTurn(id.to_owned())
            } else if matches!(key, KeyInput::Ctrl('c'))
                && !state.conversation.run_active_projection()
            {
                handle_ctrl_c(state, last_ctrl_c)
            } else {
                return None;
            }
        }
        _ => return None,
    })
}

fn handle_ctrl_c(state: &mut UiState, last_ctrl_c: &mut Option<Instant>) -> UiAction {
    let now = Instant::now();
    let quit =
        last_ctrl_c.is_some_and(|last| now.duration_since(last) < Duration::from_millis(900));
    *last_ctrl_c = Some(now);

    if quit {
        UiAction::Quit
    } else {
        state.editor.clear();
        state.slash_menu.open();
        UiAction::None
    }
}

fn handle_text_key(state: &mut UiState, key: KeyInput, agents: &AgentCatalog) {
    match key {
        KeyInput::Up => state.editor.move_cursor_up(),
        KeyInput::Down => state.editor.move_cursor_down(),
        _ => {
            if matches!(
                state.editor.handle_input(&key),
                Some(phi_tui::EditorChange::Text | phi_tui::EditorChange::Cursor)
            ) {
                update_completion_menus(state, agents);
            }
        }
    }
}

fn handle_file_mention_key(
    state: &mut UiState,
    key: KeyInput,
    agents: &AgentCatalog,
) -> anyhow::Result<UiAction> {
    match key {
        KeyInput::Up => state
            .file_mentions
            .menu
            .move_up(state.file_mentions.items().len()),
        KeyInput::Down => state
            .file_mentions
            .menu
            .move_down(state.file_mentions.items().len()),
        KeyInput::Tab | KeyInput::Enter => apply_completion(state, &key, agents),
        KeyInput::Esc | KeyInput::Ctrl('c') => state.file_mentions.close(),
        _ => {
            if state.file_mentions.is_path_menu() {
                state.file_mentions.close();
            }
            handle_text_key(state, key, agents);
        }
    }
    Ok(UiAction::None)
}

fn handle_picker_key(state: &mut UiState, key: KeyInput) -> UiAction {
    if key == KeyInput::Ctrl('c')
        && state.active_menu == Some(crate::interactive::state::MenuKind::Switch)
    {
        return exit_switch_menu(state);
    }
    if state.naming_switch {
        return handle_switch_name_key(state, key);
    }

    if let Some(picker) = state
        .picker
        .as_mut()
        .filter(|picker| matches!(picker.kind, PickerKind::Resume))
    {
        if !state.features.sessions.deletion {
            state.picker_confirming_delete = None;
            if key == KeyInput::Ctrl('d') {
                return UiAction::None;
            }
        }
        let action = handle_resume_picker_input(picker, &mut state.picker_confirming_delete, &key);
        return apply_resume_picker_action(state, action);
    }

    if let Some(action) = handle_delete_confirmation(state, &key) {
        return action;
    }
    if let Some(action) = edit_selected_switch_alias(state, &key) {
        return action;
    }

    match key {
        KeyInput::Left => return cycle_selected_switch_field(state, -1),
        KeyInput::Right => return cycle_selected_switch_field(state, 1),
        _ => {}
    }

    let Some(picker) = &mut state.picker else {
        return UiAction::None;
    };
    let outcome = if matches!(picker.kind, PickerKind::Rewind) {
        state.rewind_search.handle_input(picker, &key)
    } else {
        picker.handle_input_with_filter(&key, filter_items)
    };
    match outcome {
        InputOutcome::Action(PickerAction::Cancelled) => cancel_picker(state),
        InputOutcome::Action(PickerAction::Selected(value)) => pick_value(state, value),
        InputOutcome::Consumed | InputOutcome::Ignored => UiAction::None,
    }
}

fn apply_resume_picker_action(state: &mut UiState, action: ResumePickerAction) -> UiAction {
    match action {
        ResumePickerAction::None => UiAction::None,
        ResumePickerAction::Selected(value) => pick_value(state, value),
        ResumePickerAction::Cancelled => cancel_picker(state),
        ResumePickerAction::Delete(value) => {
            state.picker_confirming_delete = None;
            if let Some(picker) = state.picker.as_mut() {
                picker.title = super::picker::session::RESUME_PICKER_TITLE.into();
            }
            UiAction::DeletePick(value)
        }
    }
}

fn filter_items(items: &[SelectItem], query: &str) -> Vec<SelectItem> {
    if query.trim().is_empty() {
        return items.to_vec();
    }
    let query = query.to_lowercase();
    let tokens: Vec<_> = query
        .split(|ch: char| ch.is_whitespace() || ch == '/')
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.is_empty() {
        return items.to_vec();
    }
    let mut matches = items
        .iter()
        .filter_map(|item| {
            let haystack = format!("{} {}", item.label, item.description).to_lowercase();
            let score = tokens.iter().try_fold(0, |total, token| {
                fuzzy_match(&haystack, token).map(|score| total + score)
            })?;
            Some((score, item.label.len(), item))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|(score, len, _)| (*score, *len));
    matches
        .into_iter()
        .map(|(_, _, item)| item.clone())
        .collect()
}

fn handle_switch_name_key(state: &mut UiState, key: KeyInput) -> UiAction {
    let kind = state.picker.as_ref().map(|picker| picker.kind.clone());
    match key {
        KeyInput::Enter => {
            let value = state.editor.text().trim().to_string();
            if value.is_empty() && matches!(kind, Some(PickerKind::SwitchName)) {
                state.notify(NotifyKind::Warning, "switch name is empty");
                sync_switch_text_picker(state);
                return UiAction::None;
            }
            state.editor.clear();
            state.naming_switch = false;
            match kind {
                Some(PickerKind::SwitchName) => UiAction::Pick(format!("switch:add:{value}")),
                _ => UiAction::None,
            }
        }
        KeyInput::Esc => {
            state.editor.clear();
            state.naming_switch = false;
            state.close_picker();
            UiAction::Pick(String::from("switch:configure"))
        }
        _ => {
            handle_text_key(state, key, &AgentCatalog::default());
            sync_switch_text_picker(state);
            UiAction::None
        }
    }
}

fn sync_switch_text_picker(state: &mut UiState) {
    if let Some(picker) = &mut state.picker {
        picker.set_items(vec![SelectItem::with_label(
            "switch:name",
            format!("name: {}", state.editor.text()),
            "",
        )]);
    }
}

fn edit_selected_switch_alias(state: &mut UiState, key: &KeyInput) -> Option<UiAction> {
    let (switch_name, mut alias) = {
        let picker = state.picker.as_ref()?;
        if !matches!(picker.kind, PickerKind::SwitchEdit { .. }) {
            return None;
        }
        let item = picker.selected_item()?;
        let switch_name = item.value.strip_prefix("switch:alias:")?.to_string();
        (switch_name, item.description.clone())
    };
    match key {
        KeyInput::Char(character) => alias.push(*character),
        KeyInput::Paste(text) => alias.extend(text.chars().filter(|ch| !matches!(ch, '\r' | '\n'))),
        KeyInput::Backspace => {
            phi_tui::pop_grapheme(&mut alias);
        }
        KeyInput::Enter => {
            return Some(UiAction::None);
        }
        _ => return None,
    }
    Some(UiAction::SetSwitchAlias { switch_name, alias })
}

fn handle_delete_confirmation(state: &mut UiState, key: &KeyInput) -> Option<UiAction> {
    let value = state.picker_confirming_delete.clone()?;
    match key {
        KeyInput::Enter => {
            state.close_picker();
            Some(UiAction::DeletePick(value))
        }
        KeyInput::Esc | KeyInput::Ctrl('c') => {
            state.picker_confirming_delete = None;
            if let Some(picker) = &mut state.picker {
                picker.title = String::from("configure switch");
            }
            Some(UiAction::None)
        }
        _ => Some(UiAction::None),
    }
}

fn cancel_picker(state: &mut UiState) -> UiAction {
    let Some(picker) = &state.picker else {
        return UiAction::None;
    };
    let action = match &picker.kind {
        PickerKind::SwitchModel { switch_name } => {
            UiAction::Pick(format!("switch:edit:{switch_name}"))
        }
        PickerKind::SwitchEdit { switch_name } => {
            UiAction::Pick(format!("switch:back:configure:{switch_name}"))
        }
        PickerKind::SwitchConfigure => UiAction::Pick(String::from("switch:back")),
        _ => UiAction::None,
    };
    state.close_picker();
    action
}

fn exit_switch_menu(state: &mut UiState) -> UiAction {
    state.editor.clear();
    state.naming_switch = false;
    state.close_picker();
    UiAction::None
}

fn pick_value(state: &mut UiState, value: String) -> UiAction {
    if value.starts_with("switch:alias:") {
        return UiAction::None;
    }
    if value.starts_with("switch:set:") && !value.ends_with(":model") {
        return UiAction::None;
    }
    if !value.starts_with("switch:delete:") {
        state.close_picker();
    }
    UiAction::Pick(value)
}

fn cycle_selected_switch_field(state: &mut UiState, direction: i32) -> UiAction {
    let Some(picker) = &state.picker else {
        return UiAction::None;
    };
    let Some(item) = picker.selected_item() else {
        return UiAction::None;
    };
    if !item.value.starts_with("switch:set:") || item.value.ends_with(":model") {
        return UiAction::None;
    }
    UiAction::CycleSwitchField {
        value: item.value.clone(),
        direction,
    }
}

fn input_hint(state: &UiState) -> Option<ArgumentHint<'_>> {
    let input = state.editor.text();
    if state.editor.cursor() != input.len() || state.argument_hint.is_dismissed(input) {
        return None;
    }
    if state.file_mentions.has_mode_hint(input) {
        Some(ArgumentHint {
            start: input.len(),
            query: "",
            usage: "",
            values: vec!["-f", "-b"],
        })
    } else {
        argument_hint(input, &state.slash_commands)
    }
}

fn completion_count(state: &UiState) -> usize {
    if model::completion_query(state).is_some() {
        model::completion_items(state).len()
    } else {
        slash_matches(state).len()
    }
}

fn slash_menu_open(state: &UiState) -> bool {
    state.slash_menu.open && completion_count(state) > 0
}

fn apply_slash_command(state: &mut UiState) {
    if let Some(query) = model::completion_query(state) {
        let matches = model::completion_items(state);
        let Some(item) = matches.get(state.slash_menu.selected) else {
            return;
        };
        let replacement = item.value.clone();
        let end = state.editor.text().len();
        let start = end - query.len();
        state.editor.replace_range(start..end, &replacement);
        state.slash_menu.selected = 0;
        state.slash_menu.close();
        return;
    }
    let Some(range) = slash_range(state.editor.text()) else {
        return;
    };
    let matches = slash_matches(state);
    let Some(command) = matches.get(state.slash_menu.selected) else {
        return;
    };
    let start = range.start;
    let end = state.editor.text().len();
    let replacement = format!("/{} ", command.name);
    state.editor.replace_range(start..end, &replacement);
    state.slash_menu.open();
    state.slash_menu.selected = 0;
}

fn clamp_slash_selection(state: &mut UiState) {
    let len = completion_count(state);
    state.slash_menu.clamp(len);
}

pub(crate) fn slash_matches(state: &UiState) -> Vec<&SlashCommand> {
    if !state.slash_menu.open || model::completion_query(state).is_some() {
        return Vec::new();
    }

    let input = state.editor.text();
    let Some(range) = slash_range(input) else {
        return Vec::new();
    };
    // Keep Tab on bare /model available to enter model search.
    if !(range.start == 0 && range.prefix == MODEL_COMMAND_NAME)
        && argument_hint(input, &state.slash_commands).is_some()
    {
        return Vec::new();
    }

    matching_commands(&state.slash_commands, range.prefix)
}

pub(crate) fn slash_range(input: &str) -> Option<SlashRange<'_>> {
    let start = input
        .char_indices()
        .rev()
        .find_map(|(index, c)| c.is_whitespace().then_some(index + c.len_utf8()))
        .unwrap_or(0);
    if start != 0 && matches!(split_slash_command(input), Some((RESUME_COMMAND_NAME, _))) {
        return None;
    }
    let token = &input[start..];
    let prefix = token.strip_prefix('/')?;
    Some(SlashRange { start, prefix })
}

pub(crate) struct SlashRange<'a> {
    pub start: usize,
    pub prefix: &'a str,
}

fn insert_newline(state: &mut UiState, agents: &AgentCatalog) {
    state.editor.insert("\n");
    update_completion_menus(state, agents);
}

fn dispatch_for_action(state: &UiState, action: PromptAction) -> phi_sdk::turn::SubmissionDispatch {
    if state.conversation.run_active_projection() && action == PromptAction::FollowUp {
        phi_sdk::turn::SubmissionDispatch::FollowUp
    } else {
        phi_sdk::turn::SubmissionDispatch::Steer
    }
}

fn submit(
    state: &mut UiState,
    agents: &AgentCatalog,
    dispatch: phi_sdk::turn::SubmissionDispatch,
) -> anyhow::Result<UiAction> {
    let display = state.editor.text().trim().to_string();
    let user_prompt = state.editor.expanded_text(&display);
    let file_context = if shell_command(&user_prompt).is_none() {
        state.file_mentions.file_context(&user_prompt, agents)
    } else {
        None
    };
    if user_prompt.is_empty() {
        return Ok(UiAction::None);
    }
    let history_entry = state.editor.history_entry(display.clone());
    Ok(UiAction::Submit {
        query_prompt: QueryPrompt {
            user_prompt,
            injected_context: file_context
                .map(|content| phi_sdk::turn::InjectedContext {
                    source: phi_sdk::transcript::ContextSource::FileMention,
                    content,
                })
                .into_iter()
                .collect(),
            images: Vec::new(),
            tool_policy: Default::default(),
        },
        display,
        editor_submission: Some((history_entry, dispatch)),
    })
}

pub(in crate::interactive) fn clear_submitted_input(state: &mut UiState) {
    state.editor.clear();
    state.argument_hint.refresh(state.editor.text());
    state.file_mentions.close();
    state.slash_menu.open();
}

pub(in crate::interactive) fn paste_text(state: &mut UiState, text: &str, agents: &AgentCatalog) {
    state.editor.insert_paste(text);
    refresh_after_paste(state, agents);
}

pub(in crate::interactive) fn paste_file_paths(
    state: &mut UiState,
    paths: &[String],
    agents: &AgentCatalog,
) {
    let (before, after) = state.editor.text().split_at(state.editor.cursor());
    let joined = paths.join("\n");
    let leading = if before.ends_with(|c: char| !c.is_whitespace()) {
        " "
    } else {
        ""
    };
    let trailing = if after.starts_with(|c: char| !c.is_whitespace()) {
        " "
    } else {
        ""
    };
    state.editor.insert(&format!("{leading}{joined}{trailing}"));
    refresh_after_paste(state, agents);
}

fn refresh_after_paste(state: &mut UiState, agents: &AgentCatalog) {
    if state.file_mentions.is_path_menu() {
        state.file_mentions.close();
    }
    update_completion_menus(state, agents);
    clamp_slash_selection(state);
}

fn update_completion_menus(state: &mut UiState, agents: &AgentCatalog) {
    state.argument_hint.refresh(state.editor.text());
    if shell_command(state.editor.text()).is_some() {
        state.file_mentions.close();
        state.slash_menu.close();
        return;
    }
    let before_cursor = &state.editor.text()[..state.editor.cursor()];
    state.file_mentions.refresh(before_cursor, agents);
    if state.file_mentions.is_open() {
        state.slash_menu.close();
    } else {
        state.slash_menu.open();
        state.slash_menu.selected = if let Some(query) = model::completion_query(state) {
            preferred_highlight(
                model::completion_items(state)
                    .iter()
                    .map(|item| item.value.as_str()),
                query,
            )
        } else if let Some(range) = slash_range(state.editor.text()) {
            preferred_highlight(
                slash_matches(state)
                    .iter()
                    .map(|command| command.name.as_str()),
                range.prefix,
            )
        } else {
            0
        };
    }
}

fn apply_completion(state: &mut UiState, key: &KeyInput, agents: &AgentCatalog) {
    if state.file_mentions.is_path_menu() {
        state.file_mentions.apply_path(&mut state.editor);
        update_completion_menus(state, agents);
        return;
    }
    let Some(selected) = state.file_mentions.selected().cloned() else {
        return;
    };
    complete_mention(&mut state.editor, &selected);
    let suggest_mode = *key == KeyInput::Tab
        && selected.kind == super::mentions::MentionKind::Agent
        && state.editor.text() == format!("@{} ", selected.value);
    state.file_mentions.close();
    if selected.is_directory() {
        update_completion_menus(state, agents);
    } else if suggest_mode {
        state.file_mentions.suggest_mode(state.editor.text());
    }
}

pub(in crate::interactive) fn render_editor(
    state: &mut UiState,
    switch: &str,
    width: u16,
    theme: &Theme,
) -> (Vec<StyledLine>, Option<Cursor>) {
    state.editor.set_width(width);
    let editor_text = if state.naming_switch {
        ""
    } else {
        state.editor.text()
    };
    let editor_visual_rows = if state.naming_switch {
        1
    } else {
        state.editor.visual_rows()
    };
    let editor = Editor {
        text: editor_text.to_string(),
        height: editor_visual_rows.saturating_add(2).clamp(3, 8) as u16,
        label: None,
        cursor: Some(state.editor.cursor()),
        cursor_row: state.editor.cursor_row(),
    };
    let color = state.editor_border_color.unwrap_or(EDITOR_BORDER);
    let (mut lines, (col, row)) = editor.render_with_borders(
        &RenderContext::width(width, theme),
        0,
        [
            run_border(state, editor_text, width, color),
            switch_border(switch, width, color),
        ],
    );
    let first_line_scrolled = editor_visual_rows > lines.len().saturating_sub(2);
    highlight_bang_command(&mut lines, editor_text, width, first_line_scrolled);
    let inline_hint = input_hint(state).map(|hint| {
        let text = hint.text(state.argument_hint.selection(editor_text));
        let separator = if editor_text.ends_with(char::is_whitespace) || !hint.query.is_empty() {
            ""
        } else {
            " "
        };
        format!("{separator}{text}")
    });
    if !state.naming_switch
        && let Some(hint) = inline_hint
        && let Some(line) = lines.get_mut(usize::from(row))
    {
        *line = StyledLine::segments([
            (
                pad(line.text.trim_end(), usize::from(col)),
                ThemeColor::Default,
            ),
            (hint, ThemeColor::Dim),
        ])
        .fit(width);
    }
    (
        lines,
        Some(Cursor {
            row: row as usize,
            col,
        }),
    )
}

const EDITOR_BORDER: ThemeColor = ThemeColor::BorderMuted;

fn border_rail(width: usize, color: ThemeColor) -> StyledLine {
    StyledLine::new("─".repeat(width), color)
}

fn run_border(state: &UiState, input: &str, width: u16, color: ThemeColor) -> StyledLine {
    const PREFIX: &str = "── ";
    const SHELL_LABEL: &str = "bash";
    const MIN_TAIL: usize = 2; // space and one border cell
    let width = usize::from(width);
    let prefix_width = display_width(PREFIX);
    let room = width.saturating_sub(prefix_width + MIN_TAIL);
    let (spinner, label) = if room >= display_width(SHELL_LABEL) && shell_command(input).is_some() {
        (None, StyledSegment::new(SHELL_LABEL, ThemeColor::Success))
    } else if room > 0
        && let Some([spinner, label]) = state.conversation.run_status_view().label_segments(room)
    {
        (Some(spinner), label)
    } else {
        return border_rail(width, color);
    };
    let used = prefix_width
        + spinner
            .as_ref()
            .map_or(0, |segment| display_width(segment.text()))
        + display_width(label.text());
    StyledLine::rich_segments(
        [StyledSegment::new(PREFIX, color)]
            .into_iter()
            .chain(spinner)
            .chain([
                label,
                StyledSegment::new(format!(" {}", "─".repeat(width - used - 1)), color),
            ]),
    )
}

fn switch_border(switch: &str, width: u16, color: ThemeColor) -> StyledLine {
    const SUFFIX: &str = " ──";
    let width = usize::from(width);
    let overhead = display_width(SUFFIX) + 1; // space before the name
    let switch = truncate(switch, width.saturating_sub(overhead + 1));
    if switch.is_empty() {
        return border_rail(width, color);
    }
    let fill = "─".repeat(width - display_width(&switch) - overhead);
    StyledLine::rich_segments([
        StyledSegment::new(fill, color),
        StyledSegment::new(format!(" {switch}"), EDITOR_BORDER),
        StyledSegment::new(SUFFIX, color),
    ])
}

fn highlight_bang_command(
    lines: &mut [StyledLine],
    input: &str,
    width: u16,
    first_line_scrolled: bool,
) {
    let Some(prefix) = input.chars().next().filter(|ch| matches!(ch, '!' | '！')) else {
        return;
    };
    if first_line_scrolled {
        return;
    }
    let Some(line) = lines.get_mut(1) else {
        return;
    };
    let rest = line.text.strip_prefix(prefix).unwrap_or(&line.text);
    let prefix = prefix.to_string();
    let rest = pad(
        rest,
        usize::from(width).saturating_sub(display_width(&prefix)),
    );
    *line = StyledLine::segments([(prefix, ThemeColor::Success), (rest, ThemeColor::Default)])
        .fit(width);
}

pub(in crate::interactive) fn render_menu(
    state: &UiState,
    width: u16,
    theme: &Theme,
) -> (Vec<StyledLine>, Option<Cursor>) {
    if state.naming_switch || state.picker.is_some() {
        return super::picker::render_menu(state, width, theme);
    }
    let context = RenderContext::width(width, theme);
    let lines = if state.file_mentions.is_open() {
        state.file_mentions.render_menu(&context)
    } else {
        render_slash_menu(state, &context)
    };
    (lines, None)
}

fn render_slash_menu(state: &UiState, context: &RenderContext<'_>) -> Vec<StyledLine> {
    if !state.slash_menu.open {
        return Vec::new();
    }
    let items: Vec<_> = if model::completion_query(state).is_some() {
        model::completion_items(state)
    } else {
        slash_matches(state)
            .iter()
            .map(|command| {
                let description = match command.source {
                    SlashCommandSource::Builtin => command.description.clone(),
                    SlashCommandSource::User => format!("[u] {}", command.description),
                    SlashCommandSource::Extension => format!("[e] {}", command.description),
                };
                SelectItem::new(&command.name, description)
            })
            .collect()
    };
    if items.is_empty() {
        return Vec::new();
    }
    SelectMenu {
        title: None,
        items,
        selected: state.slash_menu.selected,
        max_visible: 5,
    }
    .render(context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{CommandArgument, CommandArguments, CommandRegistry};
    use crate::interactive::components::permission::{ConfirmState, InteractionPrompt};
    use crate::interactive::state::PickerState;

    #[test]
    fn shell_drafts_preserve_commands_and_show_mode() {
        let mut state = UiState::default();
        let theme = Theme::default();
        for (draft, command) in [
            ("!", Some("")),
            ("！ printf '%s' 'a!b'", Some("printf '%s' 'a!b'")),
            ("  ! echo @literal ", Some("echo @literal")),
            ("echo !", None),
            ("run!", None),
            ("", None),
        ] {
            state.editor.set_text(draft);
            let (lines, _) = render_editor(&mut state, "default", 30, &theme);
            assert_eq!(
                lines[0].text.contains("bash"),
                command.is_some(),
                "{draft:?}"
            );
            assert_eq!(shell_command(state.editor.text()), command, "{draft:?}");
        }
    }

    #[test]
    fn editor_rails_use_committed_border_color() {
        use crate::runtime::attachment::AgentCapabilities;

        let mut state = UiState::default();
        let theme = Theme::default();
        state.conversation.project_main_run_started();
        for rgb in [Some([0x86, 0xaf, 0x80]), None] {
            state.install_capabilities(&AgentCapabilities {
                editor_border_color: rgb,
                ..Default::default()
            });
            let expected = rgb.map_or(ThemeColor::BorderMuted, ThemeColor::Rgb);
            let (lines, _) = render_editor(&mut state, "plan", 24, &theme);
            let top = &lines[0].segments;
            assert_eq!(top[0].color(), expected);
            assert_eq!(top[1].color(), ThemeColor::Accent);
            assert_eq!(top[2].color(), ThemeColor::Muted);
            assert_eq!(top[3].color(), expected);
            let bottom = &lines.last().unwrap().segments;
            assert_eq!(bottom[0].color(), expected);
            assert_eq!(bottom[1].text(), " plan");
            assert_eq!(bottom[1].color(), ThemeColor::BorderMuted);
            assert_eq!(bottom[2].color(), expected);
        }
    }

    fn resolved_input(state: &UiState, context: InputContext, key: KeyInput) -> PromptInput {
        match state.runtime.key_bindings().resolve(context, &key) {
            Some(UiAction::Prompt(action)) => PromptInput::Action(action),
            _ => PromptInput::Key(key),
        }
    }

    fn route_editor(
        state: &mut UiState,
        key: KeyInput,
        agents: &AgentCatalog,
    ) -> anyhow::Result<InputOutcome<UiAction>> {
        let input = resolved_input(state, InputContext::Editor, key);
        route_editor_input(state, input, agents)
    }

    fn route_slash_menu(
        state: &mut UiState,
        key: KeyInput,
        agents: &AgentCatalog,
    ) -> anyhow::Result<InputOutcome<UiAction>> {
        let input = resolved_input(state, SLASH_MENU, key);
        route_slash_input(state, input, agents)
    }

    #[test]
    fn editor_remap_dispatches_typed_actions_without_stealing_text() {
        let keymap: UserKeymap = serde_json::from_str(
            r#"{
            "bindings":[{"context":"editor","bindings":{
                "enter":null, "ctrl+k":"chat:submit", "ctrl+n":"chat:newline",
                "ctrl+f":"chat:followUp"
            }}]
        }"#,
        )
        .unwrap();
        let (bindings, diagnostics) = keymap.compile();
        assert!(diagnostics.is_empty());
        let mut state = UiState::default();
        state.runtime.set_key_bindings(bindings);
        state.editor.set_text("draft");
        let press = |state: &mut UiState, key| {
            handle_terminal_event(
                state,
                &mut None,
                &AgentCatalog::default(),
                RuntimeEvent::Key(key),
            )
            .unwrap()
        };
        assert_eq!(press(&mut state, KeyInput::Enter), UiAction::None);
        assert_eq!(press(&mut state, KeyInput::Ctrl('n')), UiAction::None);
        assert_eq!(press(&mut state, KeyInput::Char('x')), UiAction::None);
        assert_eq!(state.editor.text(), "draft\nx");

        use phi_sdk::turn::SubmissionDispatch::{FollowUp, Steer};
        for (active, key, expected) in [
            (false, 'k', Steer),
            (false, 'f', Steer),
            (true, 'k', Steer),
            (true, 'f', FollowUp),
        ] {
            if active {
                state.conversation.project_main_run_started();
            }
            state.editor.set_text("draft\nx");
            let UiAction::Submit {
                query_prompt,
                editor_submission: Some((_, dispatch)),
                ..
            } = press(&mut state, KeyInput::Ctrl(key))
            else {
                panic!("Ctrl+{key} did not submit");
            };
            assert_eq!(query_prompt.user_prompt, "draft\nx");
            assert_eq!(dispatch, expected, "active={active}, Ctrl+{key}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn tab_completes_global_paths() {
        let fixture = std::env::temp_dir().join(format!("phi-path-{}", uuid::Uuid::new_v4()));
        let directory = fixture.join("Vandee");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("notes.md"), "").unwrap();
        let home = phi_sdk::workspace::expand_home_path("~")
            .canonicalize()
            .unwrap();
        let home_to_root = "../".repeat(home.ancestors().count() - 1);
        let mut state = UiState::default();
        let agents = AgentCatalog::default();
        let home_prefix = format!(
            "~/{home_to_root}{}",
            fixture.strip_prefix("/").unwrap().display()
        );
        std::fs::write(directory.join("numbers.md"), "").unwrap();
        let press = |state: &mut UiState, key| {
            assert_eq!(
                handle_terminal_event(state, &mut None, &agents, RuntimeEvent::Key(key)).unwrap(),
                UiAction::None,
            );
        };
        state.editor.set_text(format!("{home_prefix}/van"));
        press(&mut state, KeyInput::Tab);
        assert_eq!(state.editor.text(), format!("{home_prefix}/Vandee/"));

        let directory = directory.display();
        let missing = format!("{directory}/missing");
        state.editor.set_text(&missing);
        press(&mut state, KeyInput::Tab);
        assert_eq!(state.editor.text(), missing);

        let query = format!("查看 {directory}/n");
        state.editor.set_text(&query);
        press(&mut state, KeyInput::Tab);
        assert_eq!(state.editor.text(), query);
        press(&mut state, KeyInput::Down);
        press(&mut state, KeyInput::Enter);
        assert_eq!(state.editor.text(), format!("查看 {directory}/numbers.md"));
        std::fs::remove_dir_all(fixture).unwrap();
    }

    #[test]
    fn runtime_switch_picker_does_not_emit_administration() {
        let mut state = UiState::default();
        state.open_picker(
            crate::interactive::state::MenuKind::Other,
            PickerState::with_kind(
                PickerKind::RuntimeSwitch,
                "select",
                vec![SelectItem::with_label("switch:plan", "plan", "")],
            ),
        );
        assert_eq!(
            handle_picker_key(&mut state, KeyInput::Ctrl('d')),
            UiAction::None
        );
        assert!(state.picker_confirming_delete.is_none());
        assert_eq!(handle_picker_key(&mut state, KeyInput::Esc), UiAction::None);
        assert!(state.picker.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn resume_tab_completes_directory_with_spaces() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let project = root.path().join("other project");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(root.path().join("other file"), "").unwrap();
        let agents = AgentCatalog::default();
        let mut state = UiState::default();
        let registry = CommandRegistry::new(&[]);
        state.slash_commands = registry.declarations(Vec::new(), &Default::default());
        let press_tab = |state: &mut UiState| {
            handle_terminal_event(state, &mut None, &agents, RuntimeEvent::Key(KeyInput::Tab))
                .unwrap();
        };
        for input in ["/resume /", "/resume "] {
            state.editor.set_text(input);
            update_completion_menus(&mut state, &agents);
            press_tab(&mut state);
            assert!(state.file_mentions.is_path_menu(), "{input:?}");
            assert_eq!(state.editor.text(), input);
        }
        let home = phi_sdk::workspace::expand_home_path("~");
        let home_to_root = "../".repeat(home.canonicalize().unwrap().ancestors().count() - 1);
        let home_prefix = format!(
            "~/{home_to_root}{}",
            root.path().strip_prefix("/").unwrap().display()
        );
        for prefix in [root.path().display().to_string(), home_prefix] {
            state.editor.set_text(format!("/resume {prefix}/other"));
            update_completion_menus(&mut state, &agents);
            press_tab(&mut state);
            assert_eq!(
                state.editor.text(),
                format!("/resume {prefix}/other project/")
            );
            assert!(matches!(
                registry.resolve(state.editor.text()).unwrap(),
                Some(crate::commands::CommandInvocation::Builtin {
                    command: crate::commands::BuiltinCommand::ResumePicker(Some(path)),
                }) if path.canonicalize().unwrap() == project
            ));
        }
        assert!(matches!(
            registry.resolve("/resume ~").unwrap(),
            Some(crate::commands::CommandInvocation::Builtin {
                command: crate::commands::BuiltinCommand::ResumePicker(Some(path)),
            }) if path == home
        ));
        assert!(registry.resolve("/resume session-id").is_err());
    }

    #[test]
    fn resume_picker_only_emits_enabled_management_intents() {
        use crate::interactive::assembly::InteractiveFeatures;
        for (features, allowed) in [
            (InteractiveFeatures::all_enabled(), true),
            (InteractiveFeatures::default(), false),
        ] {
            let mut state = UiState {
                features,
                ..Default::default()
            };
            state.open_picker(
                crate::interactive::state::MenuKind::Other,
                PickerState::with_kind(
                    PickerKind::Resume,
                    super::super::picker::session::RESUME_PICKER_TITLE,
                    vec![SelectItem::with_label("resume:saved", "saved", "")],
                ),
            );
            assert_eq!(
                handle_picker_key(&mut state, KeyInput::Ctrl('d')),
                UiAction::None
            );
            assert_eq!(
                state.picker_confirming_delete.as_deref(),
                allowed.then_some("resume:saved")
            );
            let action = handle_picker_key(&mut state, KeyInput::Enter);
            assert_eq!(
                action,
                if allowed {
                    UiAction::DeletePick("resume:saved".into())
                } else {
                    UiAction::Pick("resume:saved".into())
                }
            );
            assert!(features.action(&action));
        }
    }

    #[test]
    fn thinking_shortcuts_preserve_editor_and_respect_overlays() {
        let mut state = UiState::default();
        state.editor.set_text("unfinished prompt");
        for (key, direction) in [(KeyInput::CtrlLeft, -1), (KeyInput::CtrlRight, 1)] {
            assert_eq!(
                state.runtime.dispatch_key(key),
                InputOutcome::Action(UiAction::AdjustThinkingLevel(direction))
            );
            assert_eq!(state.editor.text(), "unfinished prompt");
        }
        super::super::super::overlays::open_tasks(&mut state);
        for key in [KeyInput::CtrlLeft, KeyInput::CtrlRight] {
            assert!(!matches!(
                state.runtime.dispatch_key(key),
                InputOutcome::Action(UiAction::AdjustThinkingLevel(_))
            ));
        }
    }

    #[test]
    fn bash_handoff_and_unified_tasks_have_distinct_bindings() {
        let mut state = UiState::default();
        for (key, completion) in [
            ('b', BashCompletion::Passive),
            ('B', BashCompletion::Resume),
        ] {
            assert_eq!(
                state.runtime.dispatch_key(KeyInput::Ctrl(key)),
                InputOutcome::Action(UiAction::BackgroundRunningBash(completion))
            );
        }
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('t')),
            InputOutcome::Action(UiAction::ToggleTasks)
        );
        super::super::super::overlays::open_tasks(&mut state);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('b')),
            InputOutcome::Action(UiAction::None)
        );
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('t')),
            InputOutcome::Action(UiAction::CloseActiveOverlay)
        );
    }

    fn example_command() -> SlashCommand {
        let mut command = SlashCommand::extension("example", "test command");
        let mut arguments = CommandArguments::new("<Alpha> [prompt] | -- <prompt>", &["Alpha"]);
        arguments.prompt_tail = true;
        command.arguments = Some(arguments);
        command
    }

    #[test]
    fn extension_hints_use_public_actions_and_prompt_tail() {
        let commands = [example_command()];
        let hint = argument_hint("/example ", &commands).unwrap();
        assert_eq!(hint.values, ["Alpha", "--"]);
        let hint = argument_hint("/example Al", &commands).unwrap();
        assert_eq!(hint.values, ["Alpha"]);
        for (input, usage) in [
            ("/example Alpha ", "[prompt]"),
            ("/example -- ", "<prompt>"),
        ] {
            assert_eq!(argument_hint(input, &commands).unwrap().usage, usage);
        }
        for input in ["/example B", "/example Alpha details", "/example -- B"] {
            assert!(argument_hint(input, &commands).is_none(), "{input}");
        }
    }

    #[test]
    fn slash_argument_hints_preview_and_confirm_canonical_values() {
        let agents = AgentCatalog::default();
        let settings = crate::config::Settings {
            switches: Some(vec![crate::config::SwitchConfig {
                name: "coding".into(),
                alias: Some("dev".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut commands = CommandRegistry::new(&[]).declarations(Vec::new(), &settings);
        commands.push(example_command());
        for (input, confirmed, preview) in [
            ("/example Al", "/example Alpha ", "/example Alpha"),
            ("/switch c", "/switch coding ", "/switch coding"),
            ("/switch dev", "/switch coding ", "/switch dev [coding]"),
            (
                "/login o",
                "/login openai ",
                "/login o [openai | openai-codex]",
            ),
        ] {
            for key in [KeyInput::Tab, KeyInput::Enter] {
                let mut state = UiState::default();
                state.slash_commands = commands.clone();
                state.editor.set_text(input);
                update_completion_menus(&mut state, &agents);
                let (lines, _) = render_editor(&mut state, "", 100, &Theme::default());
                assert!(
                    lines.iter().any(|line| line.text.contains(preview)),
                    "{input}"
                );
                assert_eq!(state.editor.text(), input);
                assert!(matches!(
                    route_editor(&mut state, key, &agents).unwrap(),
                    InputOutcome::Consumed
                ));
                assert_eq!(state.editor.text(), confirmed);
            }
        }
        for input in [
            "/model update",
            "/login openai",
            "/switch unknown",
            "/switch plan",
            "/switch dev ",
            "/switch p extra",
            "text /switch p",
            "/switch\n",
        ] {
            let mut state = UiState::default();
            state.slash_commands = commands.clone();
            state.editor.set_text(input);
            assert!(input_hint(&state).is_none(), "{input}");
        }
    }

    #[test]
    fn empty_slash_arguments_submit_without_accepting_candidates() {
        let agents = AgentCatalog::default();
        let mut commands = CommandRegistry::new(&[]).declarations(Vec::new(), &Default::default());
        let mut memory = SlashCommand::builtin("memory-check", "check memory");
        memory.arguments = Some(CommandArguments::new("[--global]", &["--global"]));
        commands.push(memory);
        for name in ["model", "login", "switch", "memory-check"] {
            for separator in ["", " ", "  ", "\t", "\u{2003}"] {
                let mut state = UiState::default();
                state.slash_commands = commands.clone();
                state.editor.set_text(format!("/{name}{separator}"));
                update_completion_menus(&mut state, &agents);
                let action = handle_terminal_event(
                    &mut state,
                    &mut None,
                    &agents,
                    RuntimeEvent::Key(KeyInput::Enter),
                )
                .unwrap();
                let UiAction::Submit { display, .. } = action else {
                    panic!("empty arguments must submit /{name}, not accept a candidate");
                };
                assert_eq!(display, format!("/{name}"));
            }
        }
        let mut state = UiState::default();
        state.slash_commands = commands;
        state.editor.set_text("/mod");
        update_completion_menus(&mut state, &agents);
        route_slash_menu(&mut state, KeyInput::Tab, &agents).unwrap();
        assert_eq!(state.editor.text(), "/model ");
        assert!(matches!(
            route_editor(&mut state, KeyInput::Enter, &agents).unwrap(),
            InputOutcome::Action(UiAction::Submit { display, .. }) if display == "/model"
        ));
    }

    #[test]
    fn model_completion_reuses_slash_menu_and_submits_selection() {
        let agents = AgentCatalog::default();
        for query in ["son", "SON", "snt", "first/son", "first/sonnet/v2"] {
            let mut state = UiState::default();
            state.slash_commands =
                CommandRegistry::new(&[]).declarations(Vec::new(), &Default::default());
            state.model_arguments = vec![
                CommandArgument {
                    value: "first/sonnet/v2".into(),
                    alias: Some("sonnet/v2".into()),
                },
                CommandArgument {
                    value: "second/sonnet/v2".into(),
                    alias: Some("sonnet/v2".into()),
                },
            ];
            state.editor.set_text(format!("/model {query}"));
            update_completion_menus(&mut state, &agents);
            if query != "first/sonnet/v2" {
                assert!(slash_menu_open(&state), "{query}");
                let (lines, _) = render_menu(&state, 80, &Theme::default());
                assert!(lines.iter().any(|line| line.text.contains("sonnet/v2")));
                assert!(lines.iter().any(|line| line.text.contains("first")));
                route_slash_menu(&mut state, KeyInput::Tab, &agents).unwrap();
                assert_eq!(state.editor.text(), "/model first/sonnet/v2");
            }
            assert!(!slash_menu_open(&state));
            assert!(matches!(
                route_editor(&mut state, KeyInput::Enter, &agents).unwrap(),
                InputOutcome::Action(UiAction::Submit { display, .. })
                    if display == "/model first/sonnet/v2"
            ));

            state.editor.set_text("/model son");
            update_completion_menus(&mut state, &agents);
            route_slash_menu(&mut state, KeyInput::Down, &agents).unwrap();
            assert!(matches!(
                route_slash_menu(&mut state, KeyInput::Enter, &agents).unwrap(),
                InputOutcome::Action(UiAction::Submit { display, .. })
                    if display == "/model second/sonnet/v2"
            ));

            state.editor.set_text("/model son");
            update_completion_menus(&mut state, &agents);
            route_slash_menu(&mut state, KeyInput::Esc, &agents).unwrap();
            assert!(!slash_menu_open(&state));
            assert_eq!(state.editor.text(), "/model son");
        }
    }

    #[test]
    fn model_command_tab_and_update_completion_are_preserved() {
        let agents = AgentCatalog::default();
        for input in ["/mod", "/model"] {
            let mut state = UiState::default();
            state.slash_commands =
                CommandRegistry::new(&[]).declarations(Vec::new(), &Default::default());
            state.editor.set_text(input);
            update_completion_menus(&mut state, &agents);
            route_slash_menu(&mut state, KeyInput::Tab, &agents).unwrap();
            assert_eq!(state.editor.text(), "/model ");
            assert!(!slash_menu_open(&state));
            assert!(render_menu(&state, 80, &Theme::default()).0.is_empty());
            let (lines, _) = render_editor(&mut state, "", 80, &Theme::default());
            assert!(lines.iter().flat_map(|line| &line.segments).any(|segment| {
                *segment
                    == phi_tui::StyledSegment::new("[<provider/model> | update]", ThemeColor::Dim)
            }));
            assert_eq!(state.editor.text(), "/model ");
            assert!(matches!(
                route_editor(&mut state, KeyInput::Enter, &agents).unwrap(),
                InputOutcome::Action(UiAction::Submit { display, .. }) if display == "/model"
            ));
            state.editor.set_text("/model DATE");
            update_completion_menus(&mut state, &agents);
            assert!(input_hint(&state).is_none());
            route_slash_menu(&mut state, KeyInput::Tab, &agents).unwrap();
            assert_eq!(state.editor.text(), "/model update");
            assert!(!slash_menu_open(&state));
        }
    }

    #[test]
    fn model_completion_reserves_only_available_actions() {
        use crate::commands::{BuiltinCommand, CommandInvocation, ModelCommand};

        let registry = CommandRegistry::new(&[]);
        let mut state = UiState::default();
        state.slash_commands = registry.declarations(Vec::new(), &Default::default());
        state.model_arguments = vec![CommandArgument {
            value: "test/update-model".into(),
            alias: None,
        }];
        state.editor.set_text("/model update");
        assert!(model::completion_items(&state).is_empty());

        registry.retain_supported(&mut state.slash_commands, |invocation| {
            !matches!(
                invocation,
                CommandInvocation::Builtin {
                    command: BuiltinCommand::Model(ModelCommand::Update),
                }
            )
        });
        let items = model::completion_items(&state);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "test/update-model");
    }

    #[test]
    fn argument_hints_follow_dismissal_and_editor_changes() {
        let agents = AgentCatalog::default();
        for values in [&[][..], &["fast", "full"][..]] {
            let mut command = SlashCommand::extension("inspect", "test");
            command.arguments = Some(CommandArguments::new("<mode>", values));
            let mut state = UiState::default();
            state.slash_commands = vec![command];
            state.editor.set_text("/inspect");
            update_completion_menus(&mut state, &agents);
            let (lines, _) = render_editor(&mut state, "", 100, &Theme::default());
            let expected = if values.is_empty() {
                "<mode>"
            } else {
                "[fast | full]"
            };
            assert!(lines.iter().any(|line| line.text.contains(expected)));
            assert!(slash_matches(&state).is_empty());
            route_editor(&mut state, KeyInput::Esc, &agents).unwrap();
            assert!(input_hint(&state).is_none());
            assert!(slash_matches(&state).is_empty());
            assert!(matches!(
                route_editor(&mut state, KeyInput::Enter, &agents).unwrap(),
                InputOutcome::Action(UiAction::Submit { .. })
            ));
            assert_eq!(state.editor.text(), "/inspect");
            clear_submitted_input(&mut state);
            state.editor.set_text("/inspect");
            update_completion_menus(&mut state, &agents);
            assert!(input_hint(&state).is_some());
            route_editor(&mut state, KeyInput::Esc, &agents).unwrap();
            state.editor.insert(" ");
            update_completion_menus(&mut state, &agents);
            assert!(input_hint(&state).is_some());
            for input in [
                "/inspect fast",
                "/inspect unmatched",
                "/inspect unmatched more",
            ] {
                state.editor.set_text(input);
                update_completion_menus(&mut state, &agents);
                let (lines, _) = render_editor(&mut state, "", 100, &Theme::default());
                assert!(
                    lines.iter().any(|line| line.text.trim_end() == input),
                    "{input}"
                );
                assert_eq!(state.editor.text(), input);
            }
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config { failure_persistence: None, ..Default::default() })]

        #[test]
        fn registered_arguments_cycle_without_editing(
            name in "custom-[a-z]{1,12}", count in 1usize..16, tabs in 0usize..32,
        ) {
            let values = (0..count).map(|index| format!("mode-{index}")).collect::<Vec<_>>();
            let registration = phi_sdk::extension::RegisteredCommand {
                name: name.clone(),
                description: None,
                source: "test.lua".into(),
                target: phi_sdk::extension::CommandTarget::Handler,
                arguments: Some(CommandArguments::new("<mode>", &values.iter().map(String::as_str).collect::<Vec<_>>())),
            };
            let mut state = UiState::default();
            state.slash_commands = CommandRegistry::new(&[registration]).declarations(Vec::new(), &Default::default());
            let agents = AgentCatalog::default();
            let input = format!("/{name} ");
            state.editor.set_text(&input);
            update_completion_menus(&mut state, &agents);
            sync_input_surface(&mut state);
            proptest::prop_assert_eq!(state.runtime.input_context(), InputContext::Editor);
            proptest::prop_assert!(slash_matches(&state).is_empty());
            for _ in 0..tabs {
                route_editor(&mut state, KeyInput::Tab, &agents).unwrap();
                proptest::prop_assert_eq!(state.editor.text(), input.as_str());
                proptest::prop_assert_eq!(state.editor.cursor(), input.len());
            }
            let outcome = route_editor(&mut state, KeyInput::Enter, &agents).unwrap();
            if tabs == 0 {
                proptest::prop_assert!(matches!(outcome, InputOutcome::Action(UiAction::Submit { ref display, .. }) if display == &format!("/{name}")), "unselected candidates must not be inserted");
            } else {
                proptest::prop_assert!(matches!(outcome, InputOutcome::Consumed));
                proptest::prop_assert_eq!(state.editor.text(), format!("/{name} {} ", values[tabs % count]));
                let outcome = route_editor(&mut state, KeyInput::Enter, &agents).unwrap();
                proptest::prop_assert!(matches!(outcome, InputOutcome::Action(UiAction::Submit { .. })), "confirmed arguments must submit on the next Enter");
            }
            state.editor.set_text(&input);
            update_completion_menus(&mut state, &agents);
            route_editor(&mut state, KeyInput::Tab, &agents).unwrap();
            route_editor(&mut state, KeyInput::Char(' '), &agents).unwrap();
            let outcome = route_editor(&mut state, KeyInput::Enter, &agents).unwrap();
            proptest::prop_assert!(matches!(outcome, InputOutcome::Action(UiAction::Submit { ref display, .. }) if display == &format!("/{name}")), "editing must retire the previous selection");
        }
    }

    #[test]
    fn agent_mode_hints_require_selection_before_enter_inserts() {
        let agents = AgentCatalog::new(vec![crate::resources::AgentDefinitionView {
            name: "reviewer".into(),
            description: String::new(),
        }]);
        for tabs in 0..4 {
            let mut state = UiState::default();
            state.editor.set_text("@review");
            update_completion_menus(&mut state, &agents);
            handle_file_mention_key(&mut state, KeyInput::Tab, &agents).unwrap();
            assert_eq!(state.editor.text(), "@reviewer ");
            assert!(input_hint(&state).is_some());
            for _ in 0..tabs {
                route_editor(&mut state, KeyInput::Tab, &agents).unwrap();
            }
            if tabs == 0 {
                assert!(matches!(
                    route_editor(&mut state, KeyInput::Enter, &agents).unwrap(),
                    InputOutcome::Action(UiAction::Submit { display, .. }) if display == "@reviewer"
                ));
                assert!(!state.file_mentions.has_mode_hint(state.editor.text()));
                continue;
            }
            let flag = if tabs % 2 == 0 { "-f" } else { "-b" };
            assert_eq!(state.editor.text(), "@reviewer ");
            assert!(matches!(
                route_editor(&mut state, KeyInput::Enter, &agents).unwrap(),
                InputOutcome::Consumed
            ));
            assert_eq!(state.editor.text(), format!("@reviewer {flag} "));
            assert!(!state.file_mentions.has_mode_hint(state.editor.text()));
        }
        for key in [
            KeyInput::Char('i'),
            KeyInput::Paste("inspect".into()),
            KeyInput::Esc,
        ] {
            let mut state = UiState::default();
            state.editor.set_text("@review");
            update_completion_menus(&mut state, &agents);
            handle_file_mention_key(&mut state, KeyInput::Tab, &agents).unwrap();
            route_editor(&mut state, key.clone(), &agents).unwrap();
            assert!(!state.file_mentions.has_mode_hint(state.editor.text()));
            let suffix = match key {
                KeyInput::Char(_) => "i",
                KeyInput::Paste(_) => "inspect",
                _ => "",
            };
            assert_eq!(state.editor.text(), format!("@reviewer {suffix}"));
        }
        let mut state = UiState::default();
        state.editor.set_text("inspect @review");
        update_completion_menus(&mut state, &agents);
        handle_file_mention_key(&mut state, KeyInput::Tab, &agents).unwrap();
        assert!(!state.file_mentions.has_mode_hint(state.editor.text()));
    }

    #[test]
    fn slash_highlight_prefers_insertion_prefix_without_reordering() {
        let mut state = UiState {
            slash_commands: vec![
                SlashCommand::builtin("apply-diff", ""),
                SlashCommand {
                    source: SlashCommandSource::User,
                    ..SlashCommand::builtin("diff", "")
                },
            ],
            ..UiState::default()
        };
        state.editor.set_text("/dif");
        update_completion_menus(&mut state, &AgentCatalog::default());

        assert_eq!(slash_matches(&state)[0].name, "apply-diff");
        apply_slash_command(&mut state);
        assert_eq!(state.editor.text(), "/diff ");
    }

    #[test]
    fn mention_completion_uses_cursor_and_preserves_following_text() {
        let agents = AgentCatalog::new(vec![crate::resources::AgentDefinitionView {
            name: "reviewer".into(),
            description: String::new(),
        }]);
        let mut state = UiState::default();
        state.editor.set_text("请 @rev 检查");
        for _ in " 检查".chars() {
            handle_text_key(&mut state, KeyInput::Left, &agents);
        }
        assert!(state.file_mentions.is_open());

        handle_file_mention_key(&mut state, KeyInput::Tab, &agents).unwrap();

        assert_eq!(state.editor.text(), "请 @reviewer 检查");
        assert_eq!(state.editor.cursor(), "请 @reviewer".len());
        assert!(!state.file_mentions.has_mode_hint(state.editor.text()));
    }

    #[test]
    fn completed_file_mentions_remain_normal_prompts_on_enter() {
        use super::super::mentions::{MentionKind, SelectedMention};
        use crate::interactive::agent::directed_agent_invocation;

        let agents = AgentCatalog::new(vec![crate::resources::AgentDefinitionView {
            name: "reviewer".into(),
            description: String::new(),
        }]);
        for path in ["README.md", "phi-interactive/README.md"] {
            for suffix in ["", "inspect this file"] {
                let mut state = UiState::default();
                state.editor.set_text("@READ");
                complete_mention(
                    &mut state.editor,
                    &SelectedMention {
                        kind: MentionKind::File,
                        value: path.into(),
                    },
                );
                state.editor.insert(suffix);
                let input = state.editor.text().to_owned();
                let InputOutcome::Action(UiAction::Submit {
                    query_prompt,
                    display,
                    ..
                }) = route_editor(&mut state, KeyInput::Enter, &agents).unwrap()
                else {
                    panic!("expected submitted prompt");
                };
                assert_eq!(query_prompt.user_prompt, input.trim());
                assert_eq!(query_prompt.injected_context.len(), 1);
                assert!(
                    query_prompt.injected_context[0]
                        .content
                        .contains(&format!("<file path=\"{path}\" />"))
                );
                assert!(
                    directed_agent_invocation(&display, &agents).is_none(),
                    "{display}"
                );
            }
        }
    }

    #[test]
    fn completed_agent_with_file_reference_keeps_directed_intent() {
        let agents = AgentCatalog::new(vec![crate::resources::AgentDefinitionView {
            name: "reviewer".into(),
            description: String::new(),
        }]);
        let mut state = UiState::default();
        state.editor.set_text("@review");
        update_completion_menus(&mut state, &agents);
        handle_file_mention_key(&mut state, KeyInput::Enter, &agents).unwrap();
        assert_eq!(state.editor.text(), "@reviewer ");
        state.editor.insert("inspect @README.md");
        let InputOutcome::Action(UiAction::Submit {
            query_prompt,
            display,
            ..
        }) = route_editor(&mut state, KeyInput::Enter, &agents).unwrap()
        else {
            panic!("expected submitted prompt");
        };
        let directed = crate::interactive::agent::directed_agent_invocation(&display, &agents)
            .unwrap()
            .unwrap();
        assert_eq!(directed.agent, "reviewer");
        assert_eq!(query_prompt.user_prompt, "@reviewer inspect @README.md");
        assert_eq!(query_prompt.injected_context.len(), 1);
        assert!(
            query_prompt.injected_context[0]
                .content
                .contains("<file path=\"README.md\" />")
        );
        assert!(
            !query_prompt.injected_context[0]
                .content
                .contains("<file path=\"reviewer\" />")
        );
    }

    #[tokio::test]
    async fn login_picker_selects_provider_and_cancels_without_login() {
        for (selection, expected) in [(0, "login:openai"), (1, "login:openai-codex")] {
            let mut state = UiState::default();
            crate::interactive::commands::Authentication::default()
                .execute("", &mut state)
                .await;
            let picker = state.picker.as_ref().unwrap();
            assert_eq!(picker.kind, PickerKind::Login);
            assert_eq!(picker.items[0].label, "OpenAI");
            assert_eq!(picker.items[1].label, "OpenAI Codex");
            for _ in 0..selection {
                handle_picker_key(&mut state, KeyInput::Down);
            }
            assert_eq!(
                handle_picker_key(&mut state, KeyInput::Enter),
                UiAction::Pick(expected.into())
            );
            assert!(state.picker.is_none());
        }
        for key in [KeyInput::Esc, KeyInput::Ctrl('c')] {
            let mut state = UiState::default();
            crate::interactive::commands::Authentication::default()
                .execute("", &mut state)
                .await;
            assert_eq!(handle_picker_key(&mut state, key), UiAction::None);
            assert!(state.picker.is_none());
        }
    }

    #[test]
    fn text_editing_preserves_unicode_paste_and_completion_policy() {
        let mut state = UiState::default();
        let agents = AgentCatalog::default();
        handle_text_key(&mut state, KeyInput::Paste("a\r\ne\u{301}".into()), &agents);
        assert_eq!(state.editor.text(), "a\ne\u{301}");
        handle_text_key(&mut state, KeyInput::Left, &agents);
        assert_eq!(state.editor.cursor(), 2);
        handle_text_key(&mut state, KeyInput::Right, &agents);
        handle_text_key(&mut state, KeyInput::Backspace, &agents);
        assert_eq!(state.editor.text(), "a\n");
        state.editor.clear();
        handle_text_key(&mut state, KeyInput::Char('/'), &agents);
        assert!(state.slash_menu.open);
        handle_terminal_event(
            &mut state,
            &mut None,
            &agents,
            RuntimeEvent::Key(KeyInput::ShiftEnter),
        )
        .unwrap();
        assert_eq!(state.editor.text(), "/\n");
    }

    #[test]
    fn clipboard_paths_submit_as_plain_text() {
        let mut state = UiState::default();
        let agents = AgentCatalog::default();
        let paths = ["/tmp/copied.png".into(), "/tmp/a file.txt".into()];
        state.editor.set_text("seeboth");
        for _ in 0..4 {
            state.editor.move_left();
        }
        let action = route_surface_key(
            &mut state,
            InputSurfaceKind::Editor,
            KeyInput::Ctrl('v'),
            &mut None,
            &agents,
        )
        .unwrap();
        assert!(matches!(action, UiAction::PasteClipboard));
        paste_file_paths(&mut state, &paths, &agents);
        let action = submit(
            &mut state,
            &agents,
            phi_sdk::turn::SubmissionDispatch::Steer,
        )
        .unwrap();
        assert!(matches!(action, UiAction::Submit { query_prompt, .. }
            if query_prompt.user_prompt == format!("see {}\n{} both", paths[0], paths[1])));
    }

    #[test]
    fn paste_placeholder_is_limited_to_the_editor_display() {
        let mut state = UiState::default();
        let pasted = (0..11)
            .map(|line| format!("pasted line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        state.editor.insert_paste(&pasted);

        let action = submit(
            &mut state,
            &AgentCatalog::default(),
            phi_sdk::turn::SubmissionDispatch::Steer,
        )
        .unwrap();

        let UiAction::Submit {
            query_prompt,
            display,
            ..
        } = action
        else {
            panic!("expected submitted prompt");
        };
        assert_eq!(query_prompt.user_prompt, pasted);
        assert_eq!(display, "[paste #1 +11 lines]");
    }

    #[test]
    fn control_line_edge_keys_edit_the_prompt() {
        let mut state = UiState::default();
        let agents = AgentCatalog::default();
        let mut last_ctrl_c = None;
        state.editor.set_text("first\nsecond");

        for (key, cursor) in [('a', "first\n".len()), ('e', "first\nsecond".len())] {
            let action = handle_terminal_event(
                &mut state,
                &mut last_ctrl_c,
                &agents,
                RuntimeEvent::Key(KeyInput::Ctrl(key)),
            )
            .unwrap();
            assert_eq!(action, UiAction::None);
            assert_eq!(state.editor.cursor(), cursor);
        }
    }

    #[test]
    fn mounted_input_surface_owns_dynamic_context_and_priority() {
        let mut state = UiState::default();
        assert_eq!(state.runtime.input_context(), InputContext::Editor);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('o')),
            InputOutcome::Action(UiAction::ToggleAllBlocksExpanded)
        );

        state.set_interaction(InteractionPrompt::Permission(ConfirmState {
            title: String::from("confirm"),
            message: String::new(),
            choice: phi_tui::Choice::new(["Allow once", "Always", "Deny"]),
            help: String::new(),
        }));
        sync_input_surface(&mut state);

        assert_eq!(state.runtime.input_context(), InputContext::Confirm);
        let theme = phi_tui::Theme::default();
        for width in [0, 1, 12, 48, 120] {
            for height in [0, 1, 3, 8] {
                let context = phi_tui::RenderContext::new(
                    phi_tui::RenderArea {
                        width,
                        height: Some(height),
                    },
                    &theme,
                );
                let lines = state.interaction_lines(&context).unwrap();
                assert!(lines.len() <= height);
                assert!(
                    lines
                        .iter()
                        .all(|line| phi_tui::text::display_width(&line.text) <= width as usize)
                );
                if width == 120 && height == 8 {
                    assert!(
                        lines
                            .iter()
                            .any(|line| line.text.contains("[ Allow once ]"))
                    );
                }
            }
        }
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::Permission(PermissionChoice::AllowOnce))
        );

        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('o')),
            InputOutcome::Consumed
        );
        for key in ['y', 'a'] {
            assert_eq!(
                state.runtime.dispatch_key(KeyInput::Ctrl(key)),
                InputOutcome::Consumed
            );
        }
        state.runtime.dispatch_key(KeyInput::Left);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::Permission(PermissionChoice::Deny))
        );
        state.runtime.dispatch_key(KeyInput::Tab);
        state.runtime.dispatch_key(KeyInput::Right);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::Permission(PermissionChoice::AllowAlways))
        );
        let session = crate::session::new("local", "test", 1_000, std::path::Path::new("/tmp"));
        state.conversation.project_main_event(
            phi_sdk::PhiEvent::TurnStarted {
                submission_id: None,
                prompt: "test".into(),
                source: "interactive".into(),
            },
            Some(("active-turn", &session)),
        );
        for key in [KeyInput::Esc, KeyInput::Ctrl('c')] {
            assert_eq!(
                handle_terminal_event(
                    &mut state,
                    &mut None,
                    &AgentCatalog::default(),
                    RuntimeEvent::Key(key),
                )
                .unwrap(),
                UiAction::Permission(PermissionChoice::Cancel)
            );
        }
        assert!(state.interaction.is_some());

        state.runtime.set_key_bindings(key_bindings().bind(
            InputContext::Confirm,
            KeyInput::Right,
            UiAction::Resize,
        ));
        sync_input_surface(&mut state);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Right),
            InputOutcome::Action(UiAction::Resize)
        );
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::Permission(PermissionChoice::AllowAlways))
        );

        super::super::super::overlays::open_tasks(&mut state);
        let overlay_focus = state.runtime.active_focus();
        sync_input_surface(&mut state);
        assert_eq!(state.runtime.active_focus(), overlay_focus);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Esc),
            InputOutcome::Action(UiAction::CloseActiveOverlay)
        );
        super::super::super::overlays::close_active(&mut state);
        sync_input_surface(&mut state);
        assert_eq!(state.runtime.input_context(), InputContext::Confirm);

        state.clear_interaction();
        sync_input_surface(&mut state);
        assert_eq!(state.runtime.input_context(), InputContext::Editor);
        assert_eq!(
            handle_terminal_event(
                &mut state,
                &mut None,
                &AgentCatalog::default(),
                RuntimeEvent::Key(KeyInput::Esc),
            )
            .unwrap(),
            UiAction::InterruptTurn("active-turn".into())
        );
        state.input_surface.activate(
            &mut state.runtime,
            InputSurfaceKind::Subagent,
            InputContext::Transcript,
        );
        assert_eq!(state.runtime.input_context(), InputContext::Transcript);
        let revision = state.runtime.render_revision();
        state.input_surface.activate(
            &mut state.runtime,
            InputSurfaceKind::Subagent,
            InputContext::Transcript,
        );
        assert_eq!(state.runtime.render_revision(), revision);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('b')),
            InputOutcome::Action(UiAction::SurfaceKey {
                surface: InputSurfaceKind::Subagent,
                key: KeyInput::Ctrl('b'),
            })
        );
    }

    #[test]
    fn mounted_mcp_url_maps_actions_without_settling_the_request() {
        use crate::interactive::components::panel::mcp::ElicitationState;
        let request = phi_sdk::extension::mcp::McpElicitationRequest::Url {
            server: "server".into(),
            protocol_request_id: serde_json::json!(1),
            parent_tool_call_id: None,
            message: "Continue".into(),
            url: "https://example.com/login".into(),
            elicitation_id: "request".into(),
        };
        let mut state = UiState::default();
        super::super::super::overlays::open_tasks(&mut state);
        let overlay_focus = state.runtime.active_focus();
        state.set_interaction(InteractionPrompt::Elicitation(
            ElicitationState::from_request(&request).unwrap(),
        ));
        sync_input_surface(&mut state);
        assert_eq!(state.runtime.active_focus(), overlay_focus);
        super::super::super::overlays::close_active(&mut state);
        sync_input_surface(&mut state);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::McpElicitationOpenUrl(
                "https://example.com/login".into()
            ))
        );
        assert!(state.interaction.is_some());
        state.runtime.dispatch_key(KeyInput::Right);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::McpElicitationSubmit(None))
        );
        state.runtime.dispatch_key(KeyInput::Tab);
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Enter),
            InputOutcome::Action(UiAction::McpElicitationDecline)
        );
        assert_eq!(
            state.runtime.dispatch_key(KeyInput::Ctrl('c')),
            InputOutcome::Action(UiAction::McpElicitationCancel)
        );
        assert!(state.interaction.is_some());
        state.clear_interaction();
        sync_input_surface(&mut state);
        assert_eq!(state.runtime.input_context(), InputContext::Editor);
    }

    #[test]
    fn queue_edit_key_is_scoped_to_prompt_surfaces() {
        let bindings = key_bindings();
        for context in [
            InputContext::Editor,
            InputContext::custom("slash_menu"),
            InputContext::custom("file_mentions"),
        ] {
            assert_eq!(
                bindings.resolve(context, &KeyInput::AltUp),
                Some(UiAction::EditQueuedMessages)
            );
        }
        for context in [
            InputContext::Picker,
            InputContext::Transcript,
            InputContext::Confirm,
            InputContext::custom("picker.switch_name"),
        ] {
            assert_eq!(bindings.resolve(context, &KeyInput::AltUp), None);
        }
        let mut state = UiState::default();
        assert!(matches!(
            handle_terminal_event(
                &mut state,
                &mut None,
                &AgentCatalog::default(),
                RuntimeEvent::Key(KeyInput::AltUp)
            )
            .unwrap(),
            UiAction::EditQueuedMessages,
        ));
    }

    #[test]
    fn escape_dismisses_completion_before_interrupting() {
        let agents = AgentCatalog::new(vec![crate::resources::AgentDefinitionView {
            name: "reviewer".into(),
            description: String::new(),
        }]);
        let session = crate::session::new("local", "test", 1_000, std::path::Path::new("/tmp"));
        for (draft, context, delay_ms) in [
            ("/insp", SLASH_MENU, Some(60_000)),
            ("@rev", FILE_MENTIONS, Some(0)),
            ("/inspect", InputContext::Editor, None),
        ] {
            let mut state = UiState::default();
            let mut command = SlashCommand::extension("inspect", "test");
            command.arguments = Some(CommandArguments::new("<mode>", &["fast", "full"]));
            state.slash_commands = vec![command];
            state.editor.set_text(draft);
            update_completion_menus(&mut state, &agents);
            sync_input_surface(&mut state);
            assert_eq!(state.runtime.input_context(), context);
            if context == InputContext::Editor {
                assert!(input_hint(&state).is_some());
            }
            state.conversation.project_main_event(
                phi_sdk::PhiEvent::TurnStarted {
                    submission_id: None,
                    prompt: "test".into(),
                    source: "interactive".into(),
                },
                Some(("turn", &session)),
            );
            if let Some(delay_ms) = delay_ms {
                state
                    .conversation
                    .project_event(phi_sdk::PhiEvent::ProviderRecovery {
                        recovery: phi_sdk::ProviderRecovery {
                            reason: phi_sdk::RecoveryReason::ProviderRetry,
                            attempt: 1,
                            max_attempts: 3,
                            delay_ms,
                            provider: "local".into(),
                            model: "test".into(),
                        },
                    });
            }
            let escape = |state: &mut UiState| {
                handle_terminal_event(state, &mut None, &agents, RuntimeEvent::Key(KeyInput::Esc))
                    .unwrap()
            };
            assert_eq!(escape(&mut state), UiAction::None, "{draft}, {delay_ms:?}");
            assert_eq!(state.editor.text(), draft);
            assert!(!slash_menu_open(&state));
            assert!(!state.file_mentions.is_open());
            assert!(input_hint(&state).is_none());
            assert_eq!(
                escape(&mut state),
                if delay_ms.is_some() {
                    UiAction::CancelRetry
                } else {
                    UiAction::InterruptTurn("turn".into())
                }
            );
        }
    }

    #[test]
    fn retry_snapshot_restores_countdown_and_intent() {
        use phi_sdk::agent_instance::{
            AgentInstanceId, AgentInstanceSnapshot, AgentInstanceStatus, LiveRunSnapshot,
            ProviderRetrySnapshot,
        };

        let mut state = UiState::default();
        let snapshot = AgentInstanceSnapshot {
            id: AgentInstanceId::new("main"),
            definition: None,
            working_dir: "/tmp".into(),
            status: AgentInstanceStatus::Running,
            active_turn_id: Some("turn".into()),
            live_run: Some(LiveRunSnapshot {
                provider_retry: Some(ProviderRetrySnapshot {
                    recovery: phi_sdk::ProviderRecovery {
                        reason: phi_sdk::RecoveryReason::ProviderRetry,
                        attempt: 2,
                        max_attempts: 3,
                        delay_ms: 60_000,
                        provider: "local".into(),
                        model: "test".into(),
                    },
                    deadline: chrono::Utc::now() + chrono::Duration::seconds(20),
                }),
                ..Default::default()
            }),
            progress: None,
            bash_executions: Vec::new(),
            pending_interactions: Vec::new(),
            latest_error: None,
            revision: 1,
        };
        state.conversation.restore_live_run(&snapshot);
        let status = &state.conversation.run_status_view().render(100)[1].text;
        assert!(status.contains("Retrying (2/3)"));
        assert!(!status.contains("60s"));
        assert!(state.conversation.projected_retry().is_some());
    }

    #[test]
    fn shell_owns_interrupt_while_a_turn_is_active() {
        let mut state = UiState::default();
        let session = crate::session::new("local", "test", 1_000, std::path::Path::new("/tmp"));
        state.conversation.project_main_event(
            phi_sdk::PhiEvent::TurnStarted {
                submission_id: None,
                prompt: "test".into(),
                source: "interactive".into(),
            },
            Some(("active-turn", &session)),
        );
        state
            .conversation
            .project_event(phi_sdk::PhiEvent::ProviderRecovery {
                recovery: phi_sdk::ProviderRecovery {
                    reason: phi_sdk::RecoveryReason::ProviderRetry,
                    attempt: 1,
                    max_attempts: 3,
                    delay_ms: 0,
                    provider: "local".into(),
                    model: "test".into(),
                },
            });
        let press = |state: &mut UiState, key| {
            handle_terminal_event(
                state,
                &mut None,
                &AgentCatalog::default(),
                RuntimeEvent::Key(key),
            )
            .unwrap()
        };
        state.shell_foreground = Some("host-shell".into());
        for key in [KeyInput::Esc, KeyInput::Ctrl('c')] {
            assert_eq!(
                press(&mut state, key),
                UiAction::StopShell("host-shell".into())
            );
        }
        state.shell_foreground = None;
        assert_eq!(press(&mut state, KeyInput::Esc), UiAction::CancelRetry);
        assert_eq!(
            press(&mut state, KeyInput::Ctrl('c')),
            UiAction::InterruptTurn("active-turn".into())
        );
    }

    #[test]
    fn switch_escape_navigates_and_ctrl_c_exits() {
        let mut state = UiState::default();
        let open_configure = |state: &mut UiState| {
            state.open_picker(
                crate::interactive::state::MenuKind::Switch,
                PickerState::with_kind(PickerKind::SwitchConfigure, "configure", Vec::new()),
            );
        };

        open_configure(&mut state);
        assert_eq!(
            handle_picker_key(&mut state, KeyInput::Esc),
            UiAction::Pick(String::from("switch:back"))
        );

        state.open_picker(
            crate::interactive::state::MenuKind::Switch,
            PickerState::with_kind(PickerKind::SwitchSelect, "switches", Vec::new()),
        );
        assert_eq!(handle_picker_key(&mut state, KeyInput::Esc), UiAction::None);

        open_configure(&mut state);
        assert_eq!(
            handle_picker_key(&mut state, KeyInput::Ctrl('c')),
            UiAction::None
        );
        for (kind, escape) in [
            (
                PickerKind::SwitchEdit {
                    switch_name: "custom".into(),
                },
                "switch:back:configure:custom",
            ),
            (
                PickerKind::SwitchModel {
                    switch_name: "custom".into(),
                },
                "switch:edit:custom",
            ),
        ] {
            for key in [KeyInput::Esc, KeyInput::Ctrl('c')] {
                state.editor.replace_text("retained draft");
                state.open_picker(
                    crate::interactive::state::MenuKind::Switch,
                    PickerState::with_kind(kind.clone(), "edit", Vec::new()),
                );
                let expected = if key == KeyInput::Esc {
                    UiAction::Pick(escape.into())
                } else {
                    UiAction::None
                };
                assert_eq!(handle_picker_key(&mut state, key.clone()), expected);
                assert!(state.picker.is_none());
                assert_eq!(state.active_menu, None);
                assert_eq!(
                    state.editor.text(),
                    if key == KeyInput::Esc {
                        "retained draft"
                    } else {
                        ""
                    }
                );
            }
        }
    }

    #[test]
    fn switch_alias_backspace_removes_a_complete_grapheme() {
        let mut state = UiState::default();
        state.open_picker(
            crate::interactive::state::MenuKind::Switch,
            PickerState::with_kind(
                PickerKind::SwitchEdit {
                    switch_name: "custom".into(),
                },
                "edit",
                vec![SelectItem::with_label(
                    "switch:alias:custom",
                    "alias",
                    "ae\u{301}",
                )],
            ),
        );
        assert_eq!(
            edit_selected_switch_alias(&mut state, &KeyInput::Backspace),
            Some(UiAction::SetSwitchAlias {
                switch_name: "custom".into(),
                alias: "a".into()
            })
        );
    }

    #[test]
    fn rewind_search_matches_full_text_and_restores_selection() {
        let mut session = crate::session::new("local", "test", 1_000, std::path::Path::new("."));
        session.append_user_message("first checkpoint");
        session.append_user_message("original checkpoint");
        session.append_user_message(&format!("{} hidden keyword", "padding ".repeat(20)));
        let mut state = UiState::default();
        super::super::picker::session::open_rewind_picker(
            &mut state,
            &session,
            &Default::default(),
        );
        handle_picker_key(&mut state, KeyInput::Down);
        let original = state
            .picker
            .as_ref()
            .unwrap()
            .selected_item()
            .unwrap()
            .value
            .clone();
        let picker = state.picker.as_ref().unwrap();
        assert!(!picker.items[2].label.contains("hidden keyword"));
        let matched_id = picker.items[2].value.clone();

        handle_picker_key(&mut state, KeyInput::Char('/'));
        handle_picker_key(&mut state, KeyInput::Paste("checkpoint".into()));
        assert_eq!(
            state
                .picker
                .as_ref()
                .unwrap()
                .selected_item()
                .unwrap()
                .value,
            original
        );
        for _ in "checkpoint".chars() {
            handle_picker_key(&mut state, KeyInput::Backspace);
        }
        handle_picker_key(&mut state, KeyInput::Paste("KEYWORD hidden".into()));
        let picker = state.picker.as_ref().unwrap();
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.selected_item().unwrap().value, matched_id);
        handle_picker_key(&mut state, KeyInput::Char('x'));
        assert!(state.picker.as_ref().unwrap().items.is_empty());

        handle_picker_key(&mut state, KeyInput::Esc);
        let picker = state.picker.as_ref().unwrap();
        assert!(!picker.filterable);
        assert_eq!(picker.items.len(), 3);
        assert_eq!(picker.selected_item().unwrap().value, original);
    }

    #[test]
    fn filterable_rewind_picker_searches_tool_labels() {
        let items = vec![
            SelectItem::with_label("rewind:1", "[Edit: src/main.rs]", ""),
            SelectItem::with_label("rewind:2", "user: explain main", ""),
            SelectItem::with_label("rewind:3", "[Edit: src/lib.rs]", ""),
        ];
        let mut picker = PickerState::with_kind(PickerKind::Rewind, "rewind", items);
        let mut search = super::super::picker::session::RewindSearch::default();

        search.handle_input(&mut picker, &KeyInput::Char('/'));
        search.handle_input(&mut picker, &KeyInput::Paste("src/main edit".into()));

        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.items[0].value, "rewind:1");
    }
}

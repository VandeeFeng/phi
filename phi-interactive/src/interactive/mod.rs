//! Terminal attachment, interaction and event-to-view projection for the application.
//! Application runtime/SDK own durable facts and execution; phi-tui owns reusable terminal mechanics.

use std::time::{Duration, Instant};

use crossterm::event::EventStream;
use phi_tui::{NotifyKind, RenderPriority, TerminalGuard, TuiRenderer};

#[cfg(test)]
use crate::config::Settings;
use crate::runtime::attachment::{AgentAttachment, SaveNotice, SaveObservationCursor};
use crate::session::Session;
use phi_sdk::interaction::{InteractionEnvelope, InteractionRequest, PermissionDecision};
use phi_sdk::transcript::Transcript;

mod agent;
mod assembly;
mod commands;
mod components;
mod controller;
mod diagnostics;
mod extensions;
mod keybindings;
mod memory;
mod overlays;
mod render;
mod state;
mod terminal;
mod workspace;

use components::conversation::fullscreen::{self, FullscreenView};
use components::panel::{activities, mcp};
pub(crate) use components::permission::confirm_hook_workspace;
pub(crate) use components::picker::session::{
    ResumePickerAction, handle_resume_picker_input, resume_picker_from_summaries, session_label,
    short_time,
};
pub(crate) use components::picker::{render_resume_picker, resume_search_cursor};
pub(super) use keybindings::keybindings_schema;
pub(crate) use memory::{MemoryAdministration, MemoryNotice, RewindAnnotations, TapeReview};
pub(crate) use state::PickerState as UiPickerState;

use crate::commands::{CommandRegistry, TuiCommand};
use crate::config::TuiMode;
#[cfg(test)]
use crate::runtime::selection::SessionSelection;
#[cfg(test)]
use agent::handle_subagent_key;
use agent::{
    ActiveSubagentAction, SubagentProjection, directed_agent_invocation, drain_agent_events,
    handle_active_subagent_input, submit_prompt,
};
use assembly::InteractiveComponents;
#[cfg(test)]
use assembly::InteractiveFeatures;
pub(crate) use assembly::run_gateway;
pub use assembly::run_interactive;
use components::input::{PermissionChoice, UiAction, handle_terminal_event};
use components::permission::answer_mcp_elicitation;
use components::permission::{answer_permission, drain_permission_requests};
#[cfg(test)]
use components::picker::switch::{save_switches, set_switch_alias};
use controller::{CommandOutcome, InteractiveController};
use diagnostics::report_resource_diagnostics;
use phi_tui::{KeyInput, RuntimeEvent};
use render::{render_classic, render_current_target, render_fullscreen, render_if_due};
use state::{UiState, state_from_session};
use terminal::{clipboard, next_terminal_event};

const PHI_TITLE: &str = "φ";
const NO_MODEL_GUIDANCE: &str = "No model selected. Use /model to choose one. For a Codex subscription, run /login codex first.";
const SAVE_STATUS_INTERVAL: Duration = Duration::from_millis(100);
const SHUTDOWN_HOOK_POLL_INTERVAL: Duration = Duration::from_millis(50);
const INTERRUPTED_EXIT_CODE: i32 = 130;

fn session_terminal_title(session: &Session) -> String {
    let working_dir = std::path::Path::new(&session.working_dir);
    let directory_name = working_dir.file_name().unwrap_or(working_dir.as_os_str());
    let directory_name = directory_name.to_string_lossy();
    if session.name.is_empty() {
        format!("{PHI_TITLE} - {directory_name}")
    } else {
        format!("{PHI_TITLE} - {} - {directory_name}", session.name)
    }
}

fn set_tui_mode(
    mode: TuiMode,
    fullscreen: &mut Option<FullscreenView>,
    runtime: &mut phi_tui::TuiRuntime<UiAction>,
    terminal: &mut TerminalGuard,
    renderer: &mut TuiRenderer,
) -> anyhow::Result<()> {
    match mode {
        TuiMode::Fullscreen if fullscreen.is_none() => {
            runtime.enter_alternate_screen(terminal, renderer)?;
            *fullscreen = Some(FullscreenView::default());
        }
        TuiMode::Classic if fullscreen.is_some() => {
            runtime.leave_alternate_screen(terminal)?;
            *fullscreen = None;
        }
        _ => {}
    }
    Ok(())
}

fn fullscreen_modal_active(state: &UiState) -> bool {
    state.interaction.is_some() || state.active_overlay.is_some() || state.bash_selector.is_some()
}

fn transcript_back_key(event: &RuntimeEvent) -> bool {
    matches!(
        event,
        RuntimeEvent::Key(KeyInput::Esc | KeyInput::Char('q') | KeyInput::Ctrl('c'))
    )
}

fn reset_primary_paint(state: &mut UiState, renderer: &mut TuiRenderer) {
    // Output outside the renderer can move the primary cursor.
    *renderer = TuiRenderer::default();
    state.painted_conversation = None;
    state.pending_paint = None;
}

enum InputBarrier {
    NewPrompt,
}

enum RoundInput {
    Startup(phi_sdk::turn::TurnPrompt),
    Terminal(RuntimeEvent),
}

async fn next_round_input(
    startup_turn: &mut Option<phi_sdk::turn::TurnPrompt>,
    events: &mut (impl futures_util::Stream<Item = std::io::Result<crossterm::event::Event>> + Unpin),
    wait: Duration,
    barrier: Option<InputBarrier>,
) -> anyhow::Result<RoundInput> {
    if let Some(prompt) = startup_turn.take() {
        return Ok(RoundInput::Startup(prompt));
    }
    let event = if let Some(InputBarrier::NewPrompt) = barrier {
        // A key already waiting belongs to the old focus, not the unpainted prompt.
        match next_terminal_event(events, Duration::ZERO).await? {
            RuntimeEvent::Key(_) => RuntimeEvent::Idle,
            event => event,
        }
    } else {
        next_terminal_event(events, wait).await?
    };
    Ok(RoundInput::Terminal(event))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ShutdownState {
    #[default]
    Waiting,
    HooksWarned,
    ForceExit,
}

impl ShutdownState {
    fn advance(self, running_hooks: usize, key: KeyInput) -> Self {
        match self {
            Self::Waiting if running_hooks > 0 => Self::HooksWarned,
            Self::HooksWarned if key == KeyInput::Ctrl('c') => Self::ForceExit,
            _ => self,
        }
    }
}

#[derive(Default)]
struct SaveStatus {
    cursor: SaveObservationCursor,
    next_poll: Option<Instant>,
    instance_id: Option<String>,
}

impl SaveStatus {
    async fn poll(&mut self, instance: &AgentAttachment, state: &mut UiState) -> bool {
        let now = Instant::now();
        let id = instance.id().to_string();
        if self.instance_id.as_ref() == Some(&id) && self.next_poll.is_some_and(|next| now < next) {
            return false;
        }
        self.instance_id = Some(id);
        let notice = self.cursor.observe(instance.save_observation().await);
        self.next_poll = Some(Instant::now() + SAVE_STATUS_INTERVAL);
        match notice {
            Some(SaveNotice::Warning(message)) => {
                state.notify(phi_tui::NotifyKind::Warning, message)
            }
            Some(SaveNotice::Recovered) => {
                state.notify(phi_tui::NotifyKind::Info, "Session saving recovered")
            }
            None => return false,
        }
        true
    }
}

fn materialize_transcript_snapshot(session: &mut Session, transcript: Transcript) {
    session.set_transcript(transcript);
}

fn release_transcript_snapshot(session: &mut Session) {
    session.transcript.entries.clear();
    session.transcript.switch_snapshots.clear();
}

fn sync_transcript_projection(
    session: &mut Session,
    conversation: &mut components::conversation::ConversationView,
    transcript: &Transcript,
) -> bool {
    let changed = conversation.refresh_usage(session, transcript);
    session.transcript.id = transcript.id.clone();
    session.transcript.leaf_id = transcript.leaf_id.clone();
    session.transcript.created_at = transcript.created_at.clone();
    session.transcript.updated_at = transcript.updated_at.clone();
    session.transcript.total_tokens = transcript.total_tokens;
    session.transcript.total_cost = transcript.total_cost;
    session.transcript.total_cache_read = transcript.total_cache_read;
    session.transcript.total_cache_write = transcript.total_cache_write;
    session.total_estimated_tokens = conversation.usage.context_tokens;
    changed
}

async fn run(
    mut components: InteractiveComponents<'_>,
    owned_sessions: Option<std::sync::Arc<crate::runtime::SessionBindings>>,
    mut agent_instance: AgentAttachment,
    session: &mut Session,
    mut startup_turn: Option<phi_sdk::turn::TurnPrompt>,
    startup_warning: Option<String>,
) -> anyhow::Result<()> {
    let features = components.features();
    let tool_display_names = if features.mcp {
        mcp::tool_display_name_projection_for_session(session, &agent_instance).await?
    } else {
        Default::default()
    };
    let mut agent_events = agent_instance.subscribe();
    let mut startup_recovery = agent_instance.recover_events(&mut agent_events).await?;
    startup_recovery.declarations = features.filter(startup_recovery.declarations);
    let mut capabilities = startup_recovery.declarations.capabilities;
    report_resource_diagnostics(&capabilities).await?;
    let commands = startup_recovery.declarations.commands;
    let (keymap, warning) = match keybindings::UserKeymap::load() {
        Ok(keymap) => (keymap, None),
        Err(error) => (Default::default(), Some(format!("{error:#}"))),
    };
    *session = startup_recovery.session;
    let mut state = state_from_session(
        features,
        session,
        &capabilities,
        commands,
        tool_display_names,
        keymap,
    );
    if let Some(warning) = warning {
        state.notify(NotifyKind::Warning, warning);
    }
    state
        .conversation
        .restore_live_run(&startup_recovery.snapshot.instance);
    if let Some(message) = startup_warning {
        state.notify(NotifyKind::Warning, message);
    }
    if owned_sessions.is_some() && session.model.is_empty() {
        state.notify(NotifyKind::Warning, NO_MODEL_GUIDANCE);
    }
    let mut observed_instance_id = agent_instance.id().clone();
    let mut subagents = SubagentProjection::default();
    let mut agent_open = activities::AgentDetailOpener::default();
    let mut save_status = SaveStatus::default();
    let mut workspace = workspace::WorkspaceRefresh::default();
    subagents.restore_summaries(&mut state, session);
    release_transcript_snapshot(session);
    let mut mcp_event_rx = if features.mcp {
        agent_instance.subscribe_mcp()?
    } else {
        None
    };
    let mcp_show_status = components.mcp_show_status;
    let mcp_notify = components.mcp_notify;
    let mut last_ctrl_c: Option<Instant> = None;
    let mut pending_interaction: Option<InteractionEnvelope> = None;
    let mut interaction_owner = agent_instance.clone();
    let mut renderer = TuiRenderer::default();
    components
        .models
        .refresh_completions(&agent_instance, &mut state, session)
        .await;
    components.models.start_updates(&agent_instance);
    let mut mcp_actions = mcp::PanelActions::default();

    workspace
        .poll_target(
            &agent_instance,
            subagents.render_target(&mut state, session),
        )
        .await;
    let mut terminal_title = session_terminal_title(session);
    let mut terminal_guard = TerminalGuard::enter()?;
    terminal_guard.set_title(&terminal_title)?;
    let mut fullscreen = None;
    set_tui_mode(
        components.startup_tui_mode,
        &mut fullscreen,
        &mut state.runtime,
        &mut terminal_guard,
        &mut renderer,
    )?;
    let mut terminal_events = EventStream::new();
    let mut reading_scrollback = false;
    let mut clipboard = clipboard::ClipboardReader::default();
    render_current_target(
        &mut renderer,
        &mut subagents,
        &mut state,
        session,
        &agent_instance,
        fullscreen.as_mut(),
    )
    .await?;

    if let Some(extensions) = &components.extensions {
        extensions.ready_hook_notices(agent_instance.clone());
    }

    macro_rules! interactive_controller {
        () => {{
            InteractiveController {
                memory: components.memory,
                navigation: components.navigation,
                mcp_auth: components.mcp_auth,
                mcp_read_only: components.mcp_read_only,
                authentication: components.authentication.as_mut(),
                models: &mut components.models,
                switches: &components.switches,
                sessions: &components.sessions,
                agent_instance: &mut agent_instance,
                session,
                capabilities: &mut capabilities,
                extension_tasks: components.extensions.as_ref(),
                state: &mut state,
            }
        }};
    }

    'interactive: loop {
        let updated_title = session_terminal_title(session);
        if updated_title != terminal_title {
            terminal_guard.set_title(&updated_title)?;
            terminal_title = updated_title;
        }
        let mut needs_render = false;
        if let Some(authentication) = &mut components.authentication {
            needs_render |= authentication.poll(&mut state).await;
        }
        if agent_instance.id() != &observed_instance_id {
            agent_events = agent_instance.subscribe();
            state.agent_recovery_pending = true;
            observed_instance_id = agent_instance.id().clone();
            {
                mcp_event_rx = if features.mcp {
                    agent_instance.subscribe_mcp()?
                } else {
                    None
                };
            }
        }
        needs_render |=
            drain_agent_events(&agent_instance, &mut agent_events, &mut state, session).await;
        needs_render |= state
            .conversation
            .observe_compaction(agent_instance.snapshot().live_run.as_ref())
            && subagents.active_subagent().is_none();
        if let Some(shell) = &mut components.shell {
            needs_render |= shell.poll(&agent_instance, &mut state);
        }
        if let Some(sessions) = &owned_sessions {
            needs_render |= agent::project_session_notices(
                &mut state,
                sessions.take_notices()?,
                agent_instance.id(),
            );
        }
        needs_render |= save_status.poll(&agent_instance, &mut state).await;
        if let Some(declarations) = state.recovered_declarations.take() {
            controller::install_runtime_declarations(&mut capabilities, &mut state, declarations);
            components
                .models
                .refresh_completions(&agent_instance, &mut state, session)
                .await;
            {
                mcp::refresh_panel(&mut state, &agent_instance).await;
                mcp::refresh_tool_display_projection(&mut state, &agent_instance).await;
            }
            needs_render = true;
        }
        if state.subagent_views.is_empty() {
            subagents.restore_summaries(&mut state, session);
        }
        match subagents.poll(&agent_instance, &mut state).await {
            Ok(true) => state
                .runtime
                .request_render_with_priority(RenderPriority::Background),
            Ok(false) => {}
            Err(error) => state.notify(
                NotifyKind::Warning,
                format!("failed to observe subagents: {error}"),
            ),
        }
        let tasks_visible =
            if subagents.active_subagent().is_none() || activities::tasks_open(&state) {
                activities::TaskVisibility::Visible
            } else {
                activities::TaskVisibility::Hidden
            };
        if let Some(activities) = &mut components.activities
            && activities
                .poll(&agent_instance, &mut state, tasks_visible)
                .await
        {
            state
                .runtime
                .request_render_with_priority(RenderPriority::Background);
        }
        if let Some(workflows) = &mut components.workflow_observation
            && workflows.poll(&agent_instance, &mut state)
        {
            state
                .runtime
                .request_render_with_priority(RenderPriority::Background);
        }
        let mut prompt_opened = false;
        match subagents
            .interaction_owner(&agent_instance, pending_interaction.as_ref())
            .await
        {
            Ok((owner, requests)) => {
                interaction_owner = owner;
                let interaction_changed = drain_permission_requests(
                    &interaction_owner,
                    agent_instance.id(),
                    requests,
                    &mut pending_interaction,
                    &mut state,
                )
                .await;
                prompt_opened = interaction_changed && pending_interaction.is_some();
                needs_render |= interaction_changed;
            }
            Err(error) => {
                state.notify(
                    NotifyKind::Warning,
                    format!("failed to observe pending interactions: {error}"),
                );
                needs_render = true;
            }
        }
        if let Some(extensions) = &mut components.extensions {
            needs_render |= extensions.poll(&mut state);
        }
        {
            let mcp_changed = mcp::drain_mcp_events(
                &mut mcp_event_rx,
                &agent_instance,
                &mut state,
                mcp_show_status,
                mcp_notify,
            )
            .await;
            needs_render |= mcp_changed;
            if mcp_changed {
                needs_render |= mcp::refresh_panel(&mut state, &agent_instance).await;
            }
            needs_render |= mcp_actions.poll(&agent_instance, &mut state).await;
        }
        needs_render |= components.models.poll(&mut state, session);
        needs_render |= workspace
            .poll_target(
                &agent_instance,
                subagents.render_target(&mut state, session),
            )
            .await;
        if subagents.advance_clocks(&mut state, Instant::now()) {
            state
                .runtime
                .request_render_with_priority(RenderPriority::Animation);
        }
        let no_agents = Default::default();
        let supported_agents = if let Some(mentions) = &mut components.agent_mentions {
            mentions.refresh(&agent_instance).await?
        } else {
            &no_agents
        };
        let before_cursor = &state.editor.text()[..state.editor.cursor()];
        needs_render |= state
            .file_mentions
            .poll_paths(before_cursor, supported_agents);
        if let Some(paste) = clipboard.poll().await {
            match paste {
                Ok(clipboard::ClipboardPaste::Files(paths)) => {
                    components::input::paste_file_paths(&mut state, &paths, supported_agents);
                }
                Ok(clipboard::ClipboardPaste::Image(image)) => {
                    match clipboard.retain_image(image) {
                        Ok(path) => components::input::paste_file_paths(
                            &mut state,
                            &[path],
                            supported_agents,
                        ),
                        Err(error) => state.notify(
                            NotifyKind::Warning,
                            format!("Failed to paste clipboard image path: {error}"),
                        ),
                    }
                }
                Ok(clipboard::ClipboardPaste::Text(text)) => {
                    components::input::paste_text(&mut state, &text, supported_agents);
                }
                Ok(clipboard::ClipboardPaste::Empty) => {}
                Err(error) => state.notify(
                    NotifyKind::Warning,
                    format!("Failed to paste from clipboard: {error}"),
                ),
            }
            needs_render = true;
        }
        state.runtime.request_render_when(needs_render);
        needs_render = false;
        if state.interaction.is_some() {
            if reading_scrollback {
                state
                    .runtime
                    .enter_alternate_screen(&mut terminal_guard, &mut renderer)?;
                reading_scrollback = false;
            }
            if let Some(view) = &mut fullscreen
                && view.is_transcript()
            {
                view.close_transcript();
                state.runtime.request_immediate_render();
            }
        }
        if prompt_opened {
            state.runtime.request_immediate_render();
        }
        'input: {
            let input = next_round_input(
                &mut startup_turn,
                &mut terminal_events,
                if reading_scrollback {
                    SAVE_STATUS_INTERVAL
                } else {
                    subagents.input_timeout(&state, Instant::now())
                },
                prompt_opened.then_some(InputBarrier::NewPrompt),
            )
            .await?;
            let action = match input {
                RoundInput::Startup(prompt) => UiAction::Submit {
                    display: prompt.prompt.trim().to_owned(),
                    query_prompt: components::input::QueryPrompt {
                        user_prompt: prompt.prompt,
                        injected_context: prompt.injected_context,
                        images: prompt.images,
                        tool_policy: prompt.tool_policy,
                    },
                    editor_submission: None,
                },
                RoundInput::Terminal(RuntimeEvent::Idle) => break 'input,
                RoundInput::Terminal(event) => {
                    state.runtime.accept_event(&event);
                    if reading_scrollback {
                        if transcript_back_key(&event) {
                            state
                                .runtime
                                .enter_alternate_screen(&mut terminal_guard, &mut renderer)?;
                            reading_scrollback = false;
                            if let Some(view) = &mut fullscreen {
                                view.close_transcript();
                            }
                        }
                        break 'input;
                    }
                    if let Some(view) = &mut fullscreen {
                        let transcript = view.is_transcript();
                        let chat_controls = !fullscreen_modal_active(&state)
                            && (subagents.active_subagent().is_some()
                                || matches!(
                                    state.runtime.input_context(),
                                    phi_tui::InputContext::Editor | phi_tui::InputContext::Global
                                ));
                        let (click, highlight_changed) =
                            view.mouse((transcript || chat_controls).then_some(&event));
                        if highlight_changed
                            && !transcript
                            && chat_controls
                            && matches!(event, RuntimeEvent::Key(KeyInput::MouseDrag { .. }))
                        {
                            view.request_viewport_render(&mut state.runtime);
                        } else {
                            needs_render |= highlight_changed;
                        }
                        if let Some((row, column)) = click {
                            let mut target = subagents.render_target(&mut state, session);
                            match view.click_block(row, column, target.conversation()) {
                                fullscreen::BlockClick::Ignored => break 'input,
                                fullscreen::BlockClick::Folded => {
                                    needs_render = true;
                                    break 'input;
                                }
                                fullscreen::BlockClick::OpenFile(uri) => {
                                    if let Err(error) = open::that_detached(uri) {
                                        state.notify(
                                            NotifyKind::Warning,
                                            format!("Failed to open file link: {error}"),
                                        );
                                        needs_render = true;
                                    }
                                    break 'input;
                                }
                            }
                        } else if matches!(
                            event,
                            RuntimeEvent::Key(
                                KeyInput::MouseDown { .. }
                                    | KeyInput::MouseUp { .. }
                                    | KeyInput::MouseDrag { .. }
                                    | KeyInput::MouseCancel
                            )
                        ) {
                            break 'input;
                        } else if transcript {
                            match event {
                                _ if transcript_back_key(&event)
                                    || matches!(&event, RuntimeEvent::Key(key)
                                        if state.runtime.key_bindings().resolve(phi_tui::InputContext::Global, key)
                                            == Some(UiAction::ToggleAllBlocksExpanded)) =>
                                {
                                    view.close_transcript();
                                    needs_render = true;
                                }
                                RuntimeEvent::Key(KeyInput::Char(key @ ('[' | 'v'))) => {
                                    let lines = render::export_transcript(
                                        view,
                                        &mut subagents,
                                        &mut state,
                                        session,
                                    )?;
                                    if key == 'v' {
                                        drop(terminal_events);
                                        state
                                            .runtime
                                            .leave_alternate_screen(&mut terminal_guard)?;
                                        terminal_guard.suspend()?;
                                        let edited = terminal::edit_transcript(&lines).await;
                                        terminal_guard.resume()?;
                                        reset_primary_paint(&mut state, &mut renderer);
                                        state.runtime.enter_alternate_screen(
                                            &mut terminal_guard,
                                            &mut renderer,
                                        )?;
                                        terminal_events = EventStream::new();
                                        if let Err(error) = edited {
                                            view.close_transcript();
                                            state.notify(NotifyKind::Warning, error.to_string());
                                        }
                                        needs_render = true;
                                    } else {
                                        state
                                            .runtime
                                            .leave_alternate_screen(&mut terminal_guard)?;
                                        terminal_guard
                                            .write_scrollback(&lines, &phi_tui::Theme::default())?;
                                        reading_scrollback = true;
                                        reset_primary_paint(&mut state, &mut renderer);
                                    }
                                }
                                _ => {
                                    let mut target = subagents.render_target(&mut state, session);
                                    needs_render |=
                                        view.input(&event, target.conversation().source());
                                }
                            }
                        } else if chat_controls {
                            match event {
                                RuntimeEvent::Key(
                                    KeyInput::PageUp
                                    | KeyInput::PageDown
                                    | KeyInput::MouseScrollUp
                                    | KeyInput::MouseScrollDown,
                                ) => {
                                    let mut target = subagents.render_target(&mut state, session);
                                    if view.input(&event, target.conversation().source()) {
                                        view.request_viewport_render(&mut state.runtime);
                                    }
                                    break 'input;
                                }
                                _ => {}
                            }
                        }
                        if transcript {
                            break 'input;
                        }
                    }
                    if let Some(action) = handle_active_subagent_input(
                        &mut subagents,
                        &agent_instance,
                        &mut state,
                        &event,
                    )
                    .await?
                    {
                        match action {
                            ActiveSubagentAction::Quit => break 'interactive,
                            ActiveSubagentAction::Render => {
                                needs_render = true;
                                break 'input;
                            }
                            ActiveSubagentAction::None => break 'input,
                            ActiveSubagentAction::ToggleBlocks => UiAction::ToggleAllBlocksExpanded,
                        }
                    } else {
                        handle_terminal_event(
                            &mut state,
                            &mut last_ctrl_c,
                            supported_agents,
                            event,
                        )?
                    }
                }
            };
            if !features.action(&action) {
                let message = match &action {
                    UiAction::DeletePick(value) if value.starts_with("resume:") => {
                        "Session deletion is unavailable in this interface. Use embedded local mode."
                    }
                    _ => "This action is unavailable in this interface.",
                };
                state.notify(NotifyKind::Info, message);
                break 'input;
            }
            match action {
                UiAction::None | UiAction::SurfaceKey { .. } | UiAction::Prompt(_) => {}
                UiAction::Resize => needs_render = true,
                UiAction::PasteClipboard => {
                    if let Err(error) = clipboard.start_read() {
                        state.notify(
                            NotifyKind::Warning,
                            format!("Failed to paste from clipboard: {error}"),
                        );
                    }
                    needs_render = true;
                }
                UiAction::RunExtensionKeybinding(id) => {
                    if state
                        .picker
                        .as_ref()
                        .is_some_and(|picker| matches!(picker.kind, state::PickerKind::Rewind))
                    {
                        materialize_transcript_snapshot(
                            session,
                            agent_instance.transcript().await?,
                        );
                    }
                    if let Some(extensions) = &components.extensions {
                        extensions.run_keybinding(id, agent_instance.clone(), &state, session);
                    }
                    release_transcript_snapshot(session);
                    needs_render = true;
                }
                UiAction::Quit => break 'interactive,
                UiAction::CancelSubagent(id) => {
                    if let Err(error) = subagents.cancel(&id, &agent_instance).await {
                        state.notify(
                            NotifyKind::Warning,
                            format!("failed to cancel subagent: {error}"),
                        );
                    }
                    needs_render = true;
                }
                UiAction::EnterSubagent(id) => {
                    agent_open.start(
                        id,
                        activities::AgentOpenSource::Activity,
                        &agent_instance,
                        &mut subagents,
                        &mut state,
                    );
                    needs_render = true;
                }
                UiAction::OpenTaskOwner(id) => {
                    agent_open.start(
                        id,
                        activities::AgentOpenSource::Checklist,
                        &agent_instance,
                        &mut subagents,
                        &mut state,
                    );
                    needs_render = true;
                }
                UiAction::ToggleTasks => {
                    activities::toggle_tasks(&mut state);
                    needs_render = true;
                }
                UiAction::OpenMemoryAnchor(id) => {
                    let mut controller = interactive_controller!();
                    controller.open_memory_anchor(&id).await;
                    needs_render = true;
                }
                UiAction::CloseActiveOverlay => {
                    overlays::close_active(&mut state);
                    needs_render = true;
                }
                UiAction::CancelRetry => {
                    if let Err(error) = agent_instance.cancel_retry().await {
                        state.notify(
                            NotifyKind::Error,
                            format!("failed to cancel retry: {error}"),
                        );
                    }
                    needs_render = true;
                }
                UiAction::StopShell(id) => {
                    if let Err(error) = agent_instance.stop_shell(id).await {
                        state.notify(NotifyKind::Error, error.to_string());
                    }
                    needs_render = true;
                }
                UiAction::InterruptTurn(id) => {
                    interrupt_turn(&agent_instance, &mut state, id).await;
                    needs_render = true;
                }
                UiAction::EditQueuedMessages => {
                    agent::edit_queued_messages(&mut state, &agent_instance).await;
                    needs_render = true;
                }
                UiAction::ToggleAllBlocksExpanded => {
                    if let Some(view) = &mut fullscreen {
                        view.toggle_transcript();
                        needs_render = true;
                    } else {
                        needs_render |= subagents
                            .render_target(&mut state, session)
                            .conversation()
                            .toggle_all_collapsible_blocks();
                    }
                }
                UiAction::BackgroundRunningBash(completion) => {
                    activities::open_current_bash(
                        &agent_instance,
                        agent_instance.id().as_str(),
                        completion,
                        &mut state,
                    )
                    .await;
                    needs_render = true;
                }
                UiAction::CloseBashSelector => {
                    state.close_bash_selector();
                    needs_render = true;
                }
                UiAction::BackgroundBash {
                    owner,
                    id,
                    completion,
                } => {
                    activities::background_bash(
                        &agent_instance,
                        &owner,
                        &id,
                        completion,
                        &mut state,
                    )
                    .await;
                    needs_render = true;
                }
                UiAction::StopBash { owner, id } => {
                    activities::stop_bash(&agent_instance, &owner, &id, &mut state).await;
                    needs_render = true;
                }
                UiAction::OpenBashOutput { owner, id } => {
                    activities::open_bash_output(&agent_instance, &owner, &id, &mut state).await;
                    needs_render = true;
                }
                UiAction::Permission(choice) => {
                    let decision = match choice {
                        PermissionChoice::AllowOnce => PermissionDecision::AllowOnce,
                        PermissionChoice::AllowAlways => PermissionDecision::AllowAlways(
                            pending_permission_pattern(&pending_interaction),
                        ),
                        PermissionChoice::Deny => PermissionDecision::Deny,
                        PermissionChoice::Cancel => PermissionDecision::Cancel,
                    };
                    answer_permission(
                        &interaction_owner,
                        &mut pending_interaction,
                        &mut state,
                        session,
                        decision,
                    )
                    .await;
                    needs_render = true;
                }
                UiAction::McpElicitationSubmit(content) => {
                    answer_mcp_elicitation(
                        &mut interaction_owner,
                        &mut pending_interaction,
                        &mut state,
                        phi_sdk::extension::mcp::McpElicitationResponse::Accept { content },
                    )
                    .await;
                    needs_render = true;
                }
                UiAction::McpElicitationDecline => {
                    answer_mcp_elicitation(
                        &mut interaction_owner,
                        &mut pending_interaction,
                        &mut state,
                        phi_sdk::extension::mcp::McpElicitationResponse::Decline,
                    )
                    .await;
                    needs_render = true;
                }
                UiAction::McpElicitationCancel => {
                    answer_mcp_elicitation(
                        &mut interaction_owner,
                        &mut pending_interaction,
                        &mut state,
                        phi_sdk::extension::mcp::McpElicitationResponse::Cancel,
                    )
                    .await;
                    needs_render = true;
                }
                UiAction::McpElicitationOpenUrl(url) => {
                    if let Err(error) = mcp::open_url(&url) {
                        state.notify(
                            NotifyKind::Warning,
                            format!("failed to open MCP URL: {error}"),
                        );
                    }
                    needs_render = true;
                }
                UiAction::Pick(value) => {
                    let previous_session_id = session.id.clone();
                    if !mcp_actions
                        .handle_pick(&value, &agent_instance, &mut state)
                        .await
                    {
                        interactive_controller!().select_picker_value(value).await;
                    }
                    if session.id != previous_session_id {
                        // History revisions are view-local; a new Session must replace old scrollback.
                        // finish() is exit cleanup and would expose an unsynchronized intermediate frame.
                        renderer.invalidate_history();
                    }
                    needs_render = true;
                }
                action @ (UiAction::SetSwitchAlias { .. }
                | UiAction::CycleSwitchField { .. }
                | UiAction::DeletePick(_)) => {
                    interactive_controller!().handle_picker_action(action).await;
                    needs_render = true;
                }
                UiAction::CycleSwitch(direction) => {
                    interactive_controller!().cycle_switch(direction).await;
                    needs_render = true;
                }
                UiAction::AdjustThinkingLevel(direction) => {
                    interactive_controller!()
                        .adjust_thinking_level(direction)
                        .await;
                    needs_render = true;
                }
                UiAction::Submit {
                    query_prompt,
                    display,
                    editor_submission,
                } => {
                    let has_attachments = !query_prompt.images.is_empty()
                        || (editor_submission.is_none()
                            && !query_prompt.injected_context.is_empty());
                    if editor_submission.is_some()
                        && let Some(command) = commands::shell_command(&query_prompt.user_prompt)
                    {
                        let Some(shell) = &mut components.shell else {
                            state.notify(
                                NotifyKind::Warning,
                                "Shell commands are unavailable in this interface.",
                            );
                            break 'input;
                        };
                        if has_attachments {
                            state.notify(
                                NotifyKind::Warning,
                                "Shell commands do not accept attachments.",
                            );
                            needs_render = true;
                            break 'input;
                        }
                        shell
                            .execute(command, &display, &mut state, &agent_instance)
                            .await;
                        components::input::clear_submitted_input(&mut state);
                        needs_render = true;
                        break 'input;
                    }
                    let command = match CommandRegistry::new(&capabilities.extension_commands)
                        .resolve(&display)
                    {
                        Ok(command) => command,
                        Err(error) => {
                            state.notify(NotifyKind::Warning, error.to_string());
                            needs_render = true;
                            break 'input;
                        }
                    };
                    if let Some(command) = command {
                        if has_attachments {
                            state.notify(
                                NotifyKind::Warning,
                                "This command does not accept attachments.",
                            );
                            needs_render = true;
                            break 'input;
                        }
                        if editor_submission.is_some() {
                            components::input::clear_submitted_input(&mut state);
                        }
                        let previous_session_id = session.id.clone();
                        let outcome = interactive_controller!()
                            .execute_command(&display, command)
                            .await;
                        match outcome {
                            CommandOutcome::Handled => {}
                            CommandOutcome::Compact(instructions) => {
                                run_compaction(
                                    &agent_instance,
                                    instructions,
                                    &mut terminal_events,
                                    &mut renderer,
                                    fullscreen.as_mut(),
                                    &mut subagents,
                                    &mut state,
                                    session,
                                )
                                .await?;
                                if components.extensions.is_some() {
                                    let _ = agent_instance
                                        .extension_after_command(&display, true)
                                        .await;
                                }
                            }
                            CommandOutcome::Tui(mode) => match mode {
                                TuiCommand::Query => state.notify(
                                    NotifyKind::Info,
                                    if fullscreen.is_some() {
                                        "TUI: fullscreen"
                                    } else {
                                        "TUI: classic"
                                    },
                                ),
                                TuiCommand::Set(mode) => set_tui_mode(
                                    mode,
                                    &mut fullscreen,
                                    &mut state.runtime,
                                    &mut terminal_guard,
                                    &mut renderer,
                                )?,
                            },
                        }
                        if session.id != previous_session_id {
                            state.runtime.request_immediate_render();
                        }
                        needs_render = true;
                        break 'input;
                    }
                    if owned_sessions.is_some() && session.model.is_empty() {
                        state.notify(NotifyKind::Error, NO_MODEL_GUIDANCE);
                        needs_render = true;
                        break 'input;
                    }
                    let directed = match directed_agent_invocation(&display, supported_agents) {
                        Some(Ok(constraint)) => Some(constraint),
                        Some(Err(error)) => {
                            state.notify(NotifyKind::Error, error);
                            needs_render = true;
                            break 'input;
                        }
                        None => None,
                    };
                    let turn_prompt = phi_sdk::turn::TurnPrompt {
                        prompt: if directed.is_some() {
                            display.clone()
                        } else {
                            query_prompt.user_prompt.clone()
                        },
                        source: phi_sdk::lifecycle::UserPromptSubmitSource::Interactive,
                        injected_context: query_prompt.injected_context,
                        images: query_prompt.images,
                        tool_policy: query_prompt.tool_policy,
                    };
                    let dispatch = editor_submission.map(|(history_entry, dispatch)| {
                        components::input::clear_submitted_input(&mut state);
                        state.editor.add_history_entry(history_entry);
                        dispatch
                    });
                    submit_prompt(
                        turn_prompt,
                        display,
                        query_prompt.user_prompt,
                        &mut state,
                        session,
                        &agent_instance,
                        dispatch,
                        directed,
                    )
                    .await;
                    needs_render = true;
                }
            }
        }
        // Input gets the first chance to dismiss or change the requesting panel.
        needs_render |= agent_open.poll(&agent_instance, &mut subagents, &mut state);
        if needs_render {
            state.runtime.request_interactive_render();
        }
        // Every non-quitting round reaches one paint decision after observation and input.
        if !reading_scrollback {
            render_if_due(
                &mut renderer,
                &mut subagents,
                &mut state,
                session,
                &agent_instance,
                fullscreen.as_mut(),
            )
            .await?;
        }
        tokio::task::yield_now().await;
    }

    drop(agent_open);
    drop(mcp_actions);
    if let Some(sessions) = &owned_sessions {
        let stopping = sessions.stop(
            agent_instance.id(),
            phi_sdk::lifecycle::SessionEndReason::Quit,
        );
        tokio::pin!(stopping);
        let mut shutdown = ShutdownState::default();
        loop {
            let running_hooks = sessions.running_hook_count()?;
            let key = match next_terminal_event(&mut terminal_events, Duration::ZERO).await? {
                RuntimeEvent::Key(key) => key,
                _ => KeyInput::None,
            };
            let next = shutdown.advance(running_hooks, key);
            if next != shutdown {
                match next {
                    ShutdownState::HooksWarned => {
                        state.notify(
                            NotifyKind::Warning,
                            format!(
                                "Hooks are still running ({running_hooks}). Press Ctrl+C again to force exit; unfinished work may be lost."
                            ),
                        );
                        subagents.switch_to_main();
                        if let Some(view) = &mut fullscreen {
                            if reading_scrollback {
                                state
                                    .runtime
                                    .enter_alternate_screen(&mut terminal_guard, &mut renderer)?;
                            }
                            view.close_transcript();
                            render_fullscreen(view, &mut subagents, &mut state, session)?;
                        } else {
                            render_classic(&mut renderer, &mut subagents, &mut state, session)?;
                        }
                    }
                    ShutdownState::ForceExit => {
                        if fullscreen.is_none() {
                            let _ = renderer.finish();
                        }
                        drop(terminal_events);
                        drop(terminal_guard);
                        std::process::exit(INTERRUPTED_EXIT_CODE);
                    }
                    ShutdownState::Waiting => {}
                }
                shutdown = next;
            }
            tokio::select! {
                stopped = &mut stopping => {
                    if let Ok(stopped) = stopped {
                        *session = stopped;
                    }
                    break;
                }
                _ = tokio::time::sleep(SHUTDOWN_HOOK_POLL_INTERVAL) => {}
            }
        }
    }
    let final_notices = if let Some(sessions) = &owned_sessions {
        agent::project_session_notices(&mut state, sessions.take_notices()?, agent_instance.id())
    } else {
        false
    };
    if final_notices {
        subagents.switch_to_main();
    }
    if fullscreen.is_none() {
        if final_notices || state.runtime.render_pending() || state.runtime.render_due() {
            render_classic(&mut renderer, &mut subagents, &mut state, session)?;
        }
        renderer.finish()?;
    } else {
        if !reading_scrollback
            && final_notices
            && let Some(view) = &mut fullscreen
        {
            view.close_transcript();
            render_fullscreen(view, &mut subagents, &mut state, session)?;
        }
        state.runtime.leave_alternate_screen(&mut terminal_guard)?;
    }
    drop(terminal_events);
    terminal_guard.stop_input()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_compaction(
    attachment: &AgentAttachment,
    instructions: Option<String>,
    terminal_events: &mut EventStream,
    renderer: &mut TuiRenderer,
    mut fullscreen: Option<&mut FullscreenView>,
    subagents: &mut SubagentProjection,
    state: &mut UiState,
    session: &mut Session,
) -> anyhow::Result<()> {
    use phi_sdk::agent_instance::AgentInstanceError;

    let (cancel, cancelled) = tokio::sync::oneshot::channel();
    let mut cancel = Some(cancel);
    let compact = attachment.compact(instructions, cancelled);
    tokio::pin!(compact);
    subagents.switch_to_main();
    state.conversation.start_compaction();
    let mut repaint = true;
    let result = loop {
        repaint |= state.conversation.advance_clocks(Instant::now());
        if repaint {
            state.runtime.request_immediate_render();
            if let Some(view) = fullscreen.as_deref_mut() {
                render_fullscreen(view, subagents, state, session)?;
            } else {
                render_classic(renderer, subagents, state, session)?;
            }
            repaint = false;
        }
        let wait = state
            .conversation
            .next_clock_deadline()
            .map_or(SAVE_STATUS_INTERVAL, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
        tokio::select! {
            result = &mut compact => break result,
            event = next_terminal_event(terminal_events, wait) => {
                let event = event?;
                state.runtime.accept_event(&event);
                match event {
                    RuntimeEvent::Key(KeyInput::Esc | KeyInput::Ctrl('c')) => {
                        if let Some(cancel) = cancel.take() {
                            let _ = cancel.send(());
                        }
                    }
                    RuntimeEvent::Resize => {
                        state.runtime.terminal_resized()?;
                        repaint = true;
                    }
                    _ => {}
                }
            }
        }
    };
    state.conversation.finish_compaction();
    state.runtime.request_immediate_render();
    match result {
        Ok(Some(updated)) => {
            *session = updated;
            state.recover_history(session);
            release_transcript_snapshot(session);
        }
        Ok(None) => state.notify(NotifyKind::Info, "Nothing to compact"),
        Err(AgentInstanceError::CompactionCancelled) => {
            state.notify(NotifyKind::Info, "Compaction canceled");
        }
        Err(error) => state.notify(NotifyKind::Error, format!("Compact failed: {error}")),
    }
    Ok(())
}

fn pending_permission_pattern(pending: &Option<InteractionEnvelope>) -> String {
    match pending.as_ref().map(|envelope| &envelope.request) {
        Some(InteractionRequest::Permission(request)) => request.input.clone(),
        Some(InteractionRequest::McpElicitation(_)) | None => String::new(),
    }
}

#[cfg(test)]
pub(crate) async fn verify_subagent_view(
    main: &AgentAttachment,
    task_id: &str,
    approve_permission: bool,
) {
    let mut parent = main.session().await.unwrap();
    let mut state = state::UiState::default();
    state.features.activities = true;
    state.editor.replace_text("retained parent draft");
    let mut manager = SubagentProjection::default();
    state.subagent_views = main
        .subagents()
        .await
        .unwrap()
        .iter()
        .map(state::SubagentView::from)
        .collect();
    select_subagent_view(main, &mut state, task_id).await;
    let mut opening = activities::AgentDetailOpener::default();
    for key in [KeyInput::Tab, KeyInput::Esc] {
        opening.start(
            task_id.into(),
            activities::AgentOpenSource::Activity,
            main,
            &mut manager,
            &mut state,
        );
        assert!(manager.active_subagent().is_none());
        assert!(activities::tasks_open(&state));
        if matches!(
            state.runtime.dispatch_key(key),
            phi_tui::InputOutcome::Action(UiAction::CloseActiveOverlay)
        ) {
            overlays::close_active(&mut state);
        }
        assert!(opening.poll(main, &mut manager, &mut state));
        assert!(manager.active_subagent().is_none());
        select_subagent_view(main, &mut state, task_id).await;
    }
    opening.start(
        task_id.into(),
        activities::AgentOpenSource::Activity,
        main,
        &mut manager,
        &mut state,
    );
    opening.settle(main, &mut manager, &mut state).await;
    assert_eq!(manager.active_subagent(), Some(task_id));
    assert!(state.active_overlay.is_none());
    let target = manager.render_target(&mut state, &parent);
    assert_ne!(target.session().id, parent.id);
    assert_eq!(
        target.session().creator_id().unwrap().as_str(),
        parent.id.as_str()
    );
    assert!(matches!(
        handle_active_subagent_input(
            &mut manager,
            main,
            &mut state,
            &RuntimeEvent::Key(KeyInput::Ctrl('o')),
        )
        .await
        .unwrap(),
        Some(ActiveSubagentAction::ToggleBlocks)
    ));
    verify_subagent_permission(
        main,
        &mut manager,
        &mut state,
        &mut parent,
        approve_permission,
    )
    .await;
    assert_eq!(state.editor.text(), "retained parent draft");
}

#[cfg(test)]
pub(crate) async fn verify_subagent_interaction_scope(
    main: &AgentAttachment,
    pending: &phi_sdk::interaction::InteractionEnvelope,
) {
    let parent = main.session().await.unwrap();
    let mut state = state::UiState::default();
    state.features.activities = true;
    let mut manager = SubagentProjection::default();
    manager.settle(main, &mut state).await.unwrap();
    let (owner, requests) = manager
        .interaction_owner(main, Some(pending))
        .await
        .unwrap();
    assert_eq!(
        owner.id().as_str(),
        pending.scope.session_id.as_deref().unwrap()
    );
    let mut projected = None;
    assert!(
        drain_permission_requests(&owner, main.id(), requests, &mut projected, &mut state).await
    );
    assert!(state.interaction.is_some());
    let task = main
        .subagents()
        .await
        .unwrap()
        .into_iter()
        .find(|task| task.child_agent_id == owner.id().as_str())
        .unwrap();
    assert!(
        manager
            .open(task.child_agent_id, main, &mut state)
            .await
            .unwrap()
    );
    assert_eq!(
        manager.render_target(&mut state, &parent).session().id,
        parent.id
    );
    manager.switch_to_main();
    assert_eq!(
        owner.pending_interactions().await.unwrap()[0].request_id,
        pending.request_id
    );
}

#[cfg(test)]
async fn select_subagent_view(
    attachment: &AgentAttachment,
    state: &mut state::UiState,
    task_id: &str,
) {
    activities::TaskRefresh::default()
        .settle(attachment, state, activities::TaskVisibility::Hidden)
        .await;
    assert!(matches!(
        state.runtime.dispatch_key(KeyInput::Ctrl('t')),
        phi_tui::InputOutcome::Action(UiAction::ToggleTasks)
    ));
    overlays::open_tasks(state);
    let index = state
        .activity_agents
        .iter()
        .position(|view| view.id == task_id)
        .unwrap();
    for _ in 0..index {
        state.runtime.dispatch_key(KeyInput::Down);
    }
    assert!(matches!(state.runtime.dispatch_key(KeyInput::Enter),
        phi_tui::InputOutcome::Action(UiAction::EnterSubagent(id)) if id == task_id));
}

#[cfg(test)]
async fn verify_subagent_permission(
    main: &AgentAttachment,
    manager: &mut SubagentProjection,
    state: &mut state::UiState,
    parent: &mut Session,
    approve: bool,
) {
    let (owner, requests) = manager.interaction_owner(main, None).await.unwrap();
    let mut pending = None;
    drain_permission_requests(&owner, main.id(), requests, &mut pending, state).await;
    if pending.is_some() {
        assert_eq!(manager.render_target(state, parent).session().id, parent.id);
        assert_eq!(
            manager
                .interaction_owner(main, pending.as_ref())
                .await
                .unwrap()
                .0
                .id(),
            owner.id()
        );
    }
    handle_subagent_key(Some(KeyInput::Esc), manager, main)
        .await
        .unwrap();
    assert!(manager.active_subagent().is_none());
    assert_eq!(manager.render_target(state, parent).session().id, parent.id);
    if !approve {
        return;
    }
    assert_ne!(owner.id(), main.id());
    let allowlist = parent.permission_allowlist.clone();
    let pattern = pending_permission_pattern(&pending);
    assert!(!pattern.is_empty());
    let request_id = pending.as_ref().unwrap().request_id.clone();
    state.activate_interaction();
    state.runtime.dispatch_key(KeyInput::Right);
    assert_eq!(
        state.runtime.dispatch_key(KeyInput::Enter),
        phi_tui::InputOutcome::Action(UiAction::Permission(PermissionChoice::AllowAlways))
    );
    assert_eq!(pending.as_ref().unwrap().request_id, request_id);
    answer_permission(
        &owner,
        &mut pending,
        state,
        parent,
        PermissionDecision::AllowAlways(pattern.clone()),
    )
    .await;
    assert!(pending.is_none());
    assert!(state.interaction.is_none());
    assert_eq!(parent.permission_allowlist, allowlist);
    assert!(
        owner
            .session()
            .await
            .unwrap()
            .permission_allowlist
            .iter()
            .any(|entry| entry.pattern == pattern)
    );
    assert_eq!(
        main.session().await.unwrap().permission_allowlist,
        allowlist
    );
}

async fn interrupt_turn(agent_instance: &AgentAttachment, state: &mut state::UiState, id: String) {
    if let Err(error) = agent_instance.abort_turn(id).await {
        state.notify(NotifyKind::Error, format!("failed to cancel run: {error}"));
    }
}

#[cfg(test)]
pub(crate) async fn verify_gateway_commands(mut attachment: AgentAttachment) -> AgentAttachment {
    let mut events = attachment.subscribe();
    let recovered = attachment.recover_events(&mut events).await.unwrap();
    let mut components = InteractiveComponents::gateway();
    let features = components.features();
    let declarations = features.filter(recovered.declarations);
    let original_generation = declarations.generation_id.clone();
    let mut capabilities = declarations.capabilities;
    let mut session = recovered.session;
    let original_id = session.id.to_string();
    let mut state = state_from_session(
        features,
        &session,
        &capabilities,
        declarations.commands,
        Default::default(),
        Default::default(),
    );
    release_transcript_snapshot(&mut session);
    assert!(
        !SubagentProjection::default()
            .poll(&attachment, &mut state)
            .await
            .unwrap()
    );
    assert!(!mcp::refresh_tool_display_projection(&mut state, &attachment).await);
    let mut controller = InteractiveController {
        memory: None,
        navigation: None,
        mcp_auth: None,
        mcp_read_only: true,
        authentication: components.authentication.as_mut(),
        models: &mut components.models,
        switches: &components.switches,
        sessions: &components.sessions,
        agent_instance: &mut attachment,
        session: &mut session,
        capabilities: &mut capabilities,
        extension_tasks: components.extensions.as_ref(),
        state: &mut state,
    };
    for (prompt, expected_kind) in [
        ("/switch", state::PickerKind::RuntimeSwitch),
        ("/model", state::PickerKind::Model),
        ("/resume", state::PickerKind::Resume),
    ] {
        let command = CommandRegistry::new(&[]).resolve(prompt).unwrap().unwrap();
        Box::pin(controller.execute_command(prompt, command)).await;
        let picker = controller.state.picker.as_ref().unwrap();
        assert_eq!(picker.kind, expected_kind);
        assert!(!picker.items.is_empty(), "{prompt}");
        if prompt == "/resume" {
            let current = picker
                .items
                .iter()
                .find(|item| item.value == format!("resume:{original_id}"))
                .unwrap();
            assert_eq!(current.label, "current · retained history");
            assert!(current.description.ends_with(&original_id[..8]));
            assert!(picker.title.contains("/ search"));
            assert!(!picker.title.contains("ctrl+d"));
        }
        assert!(
            !picker
                .items
                .iter()
                .any(|item| item.value == "switch:configure")
        );
        controller.state.close_picker();
    }
    let prompt = "/resume /tmp";
    let command = CommandRegistry::new(&[]).resolve(prompt).unwrap().unwrap();
    Box::pin(controller.execute_command(prompt, command)).await;
    assert!(controller.state.picker.is_none());
    assert!(matches!(
        &controller.state.conversation.blocks.last().unwrap().block.body,
        phi_tui::BlockBody::Notify(notice)
            if notice.kind == NotifyKind::Error
                && notice.message.contains("directory selection requires local mode")
    ));
    let command = CommandRegistry::new(&[])
        .resolve("/login")
        .unwrap()
        .unwrap();
    Box::pin(controller.execute_command("/login", command)).await;
    assert!(matches!(
        &controller.state.conversation.blocks.last().unwrap().block.body,
        phi_tui::BlockBody::Notify(notice)
            if notice.kind == NotifyKind::Warning
                && notice.message == "This command is unavailable in this interface."
    ));
    Box::pin(controller.select_picker_value("switch:plan".into())).await;
    assert_eq!(controller.session.current_switch, "plan");
    controller.state.editor.set_text("retained draft");
    Box::pin(controller.reload_resources()).await;
    assert_ne!(
        controller
            .agent_instance
            .recovery()
            .await
            .unwrap()
            .declarations
            .generation_id,
        original_generation
    );
    assert_eq!(controller.state.editor.text(), "retained draft");
    assert!(
        controller
            .state
            .slash_commands
            .iter()
            .any(|command| command.name == "skill:review")
    );
    assert!(
        !controller
            .state
            .slash_commands
            .iter()
            .any(|command| command.name == "login")
    );
    Box::pin(controller.select_picker_value("model:local:selected".into())).await;
    assert_eq!(controller.session.model, "selected");
    let command = CommandRegistry::new(&[]).resolve("/new").unwrap().unwrap();
    Box::pin(controller.execute_command("/new", command)).await;
    assert_ne!(controller.session.id.as_str(), original_id);
    assert_eq!(controller.session.current_switch, "plan");
    assert_eq!(controller.session.model, "selected");
    assert_eq!(controller.session.context_window, 64_000);
    assert!(controller.session.entries.is_empty());
    assert!(
        !controller
            .state
            .slash_commands
            .iter()
            .any(|command| command.name == "login")
    );
    Box::pin(controller.select_picker_value(format!("resume:{original_id}"))).await;
    assert_eq!(controller.session.id.as_str(), original_id);
    assert_eq!(controller.session.current_switch, "plan");
    assert!(
        !controller
            .state
            .slash_commands
            .iter()
            .any(|command| command.name == "login")
    );
    attachment
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_title_tracks_session_name_and_directory() {
        let mut session =
            crate::session::new("test", "model", 1_000, std::path::Path::new("/tmp/phi"));
        assert_eq!(session_terminal_title(&session), "φ - phi");
        session.name = "review".into();
        assert_eq!(session_terminal_title(&session), "φ - review - phi");
        session.working_dir = "/tmp/other".into();
        assert_eq!(session_terminal_title(&session), "φ - review - other");
    }

    #[tokio::test]
    async fn queued_enter_does_not_reach_an_unpainted_prompt() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let mut events = futures_util::stream::poll_fn(|cx| receiver.poll_recv(cx));
        sender.send(Ok(enter.clone())).unwrap();
        for barrier in [Some(InputBarrier::NewPrompt), None] {
            assert!(matches!(
                next_round_input(&mut None, &mut events, Duration::ZERO, barrier)
                    .await
                    .unwrap(),
                RoundInput::Terminal(RuntimeEvent::Idle)
            ));
        }
        sender.send(Ok(enter)).unwrap();
        assert!(matches!(
            next_round_input(&mut None, &mut events, Duration::ZERO, None)
                .await
                .unwrap(),
            RoundInput::Terminal(RuntimeEvent::Key(KeyInput::Enter))
        ));
    }

    #[test]
    fn shutdown_warns_once_then_ctrl_c_forces_exit() {
        let waiting = ShutdownState::default();
        assert_eq!(waiting.advance(0, KeyInput::None), waiting);
        assert_eq!(waiting.advance(0, KeyInput::Ctrl('c')), waiting);
        let warned = waiting.advance(2, KeyInput::None);
        assert_eq!(warned, ShutdownState::HooksWarned);
        for key in [KeyInput::None, KeyInput::Resize, KeyInput::Char('q')] {
            assert_eq!(warned.advance(2, key), warned);
        }
        assert_eq!(warned.advance(0, KeyInput::None), warned);
        assert_eq!(
            warned.advance(2, KeyInput::Ctrl('c')),
            ShutdownState::ForceExit
        );
    }

    #[test]
    fn materializes_branch_change_with_unchanged_entry_ids() {
        let mut session =
            crate::session::new("test", "model", 1_000, &std::env::current_dir().unwrap());
        session.transcript.append_user_message("first");
        let first = session.transcript.leaf_id.clone().unwrap();
        session.transcript.append_user_message("second");
        let mut canonical = session.transcript.clone();
        canonical.select_branch(Some(&first)).unwrap();

        materialize_transcript_snapshot(&mut session, canonical.clone());

        assert_eq!(session.transcript.leaf_id, canonical.leaf_id);
        assert_eq!(session.transcript.entries.len(), canonical.entries.len());
        assert_eq!(
            session.total_estimated_tokens,
            canonical.estimated_context_tokens()
        );
        release_transcript_snapshot(&mut session);
        assert!(session.entries.is_empty());
        assert_eq!(
            session.total_estimated_tokens,
            canonical.estimated_context_tokens()
        );
    }
    use super::components::picker::switch::set_switch_model;
    use crate::config::SwitchSettings;
    use clap::Parser;
    use components::picker::{model, session as session_picker, switch};
    use phi_sdk::PhiRuntimeServices;
    use phi_sdk::extension::ExtensionRuntime;
    use phi_sdk::lifecycle::SessionStartReason;
    use phi_sdk::models::{ModelCatalog, ModelCatalogOptions};
    use phi_sdk::sandbox::Sandbox;
    use phi_tui::{BlockBody, BlockRole, HistoryBudget, RenderArea, Theme};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::render::{BuiltUiFrame, RenderTarget, build_ui_frame};
    use super::state::UiState;
    use crate::cli::Cli;
    use crate::runtime::attachment::AgentEvent;
    use crate::runtime::{
        AgentInstanceBuildOptions, AgentRuntimeAssembler, PhiBuildOptions, RuntimeBuildOptions,
        RuntimeResources,
    };

    #[tokio::test]
    async fn shortcuts_use_canonical_history_and_preserve_editor_drafts() {
        let (root, _, test_runtime) = crate::runtime::preparation::tests::session_test_runtime();
        let catalog = Arc::new(
            ModelCatalog::load(ModelCatalogOptions {
                store_path: root.join("store.json"),
                user_paths: vec![root.join("models.json")],
                offline: true,
            })
            .unwrap(),
        );
        let config = Settings {
            default_provider: Some("local".into()),
            default_model: Some("test".into()),
            switches: Some(vec![crate::config::SwitchConfig {
                name: "host-only".into(),
                prompt: Some("private-host-prompt".into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let policy = crate::runtime::TestConfiguration::new(
            Arc::new(Cli::parse_from(["phi"])),
            config,
            crate::AgentBuildOptions {
                no_tools: true,
                ..Default::default()
            },
            Vec::new(),
            catalog,
        );
        policy.install(&test_runtime.preparation);
        let settings = root.join(".phi/settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        let content = r#"{"switches":[{"name":"host-only","provider":"local","model":"test"}],"no_tools":true}"#;
        std::fs::write(&settings, content).unwrap();
        let mut session =
            crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
        session.working_dir = root.to_string_lossy().into();
        session.current_switch = "plan".into();
        session.transcript.append_user_message("rewind draft");
        let user_entry = session.leaf_id.clone().unwrap();
        session.transcript.append_assistant_message(
            Default::default(),
            None,
            vec![crate::session::ContentBlock::ToolCall {
                metadata: None,
                invalid_arguments: None,
                id: "host-anchor-call".into(),
                provider_call_id: None,
                provider_item_id: None,
                name: "tape_anchor".into(),
                args: serde_json::json!({"name": "host-anchor"}),
            }],
            "local".into(),
            phi_sdk::providers::ProviderApi::OpenAiCompletions,
            "test".into(),
            Default::default(),
            "tool_use".into(),
        );
        session.transcript.append_tool_result(
            "host-anchor-call",
            r#"{"name":"host-anchor","type":"normal"}"#,
            false,
            None,
        );
        let workflows = crate::runtime::session::SessionActivation::new(
            test_runtime.sessions.clone(),
            test_runtime.preparation.clone(),
        )
        .unwrap();
        let agent = Box::pin(workflows.start_session(session, false))
            .await
            .unwrap();
        let models = policy.model_choices_owner();
        let picker_draft = Rc::new(RefCell::new(models.picker_seed()));
        assert_eq!(
            picker_draft.borrow().switch_names(),
            ["default", "plan", "host-only"]
        );
        let mut attachment = AgentAttachment::new(
            &agent,
            test_runtime.sessions.session_access(agent.instance().id()),
            test_runtime.preparation.clone(),
        );
        let accepted = agent.current_runtime_view().await;
        let mut session = accepted.session;
        let mut capabilities = accepted.declarations.capabilities;
        let mut state = UiState {
            features: InteractiveFeatures::all_enabled(),
            ..UiState::default()
        };
        let tasks = extensions::ExtensionTaskQueue::default();
        let mut controller = InteractiveController {
            memory: Some(&policy.memory_administration()),
            navigation: Some(&workflows),
            mcp_auth: Some(&policy.mcp_auth_diagnostics()),
            mcp_read_only: false,
            authentication: None,
            models: &mut model::ModelPicker::catalog(models.clone(), picker_draft.clone()),
            switches: &switch::SwitchPicker::new()
                .with_configuration(switch::SwitchEditor::new(models, picker_draft)),
            sessions: &session_picker::SessionPicker::new(SessionSelection::Embedded(
                workflows.clone(),
            ))
            .with_deletion(session_picker::SessionDeletion::new(
                test_runtime.sessions.clone(),
            )),
            agent_instance: &mut attachment,
            session: &mut session,
            capabilities: &mut capabilities,
            extension_tasks: Some(&tasks),
            state: &mut state,
        };
        controller.state.editor.set_text("unsent draft");
        controller.state.editor.move_left();
        let cursor = controller.state.editor.cursor();
        Box::pin(controller.cycle_switch(1)).await;
        assert_eq!(controller.session.current_switch, "host-only");
        assert_eq!(controller.state.editor.text(), "unsent draft");
        assert_eq!(controller.state.editor.cursor(), cursor);
        assert_eq!(controller.session.model, "test");
        assert!(controller.session.entries.is_empty());
        assert_eq!(std::fs::read_to_string(settings).unwrap(), content);
        Box::pin(controller.execute_command(
            "/rewind",
            crate::commands::CommandInvocation::Builtin {
                command: crate::commands::BuiltinCommand::RewindPicker,
            },
        ))
        .await;
        assert!(controller.session.entries.is_empty());
        let picker = controller.state.picker.as_ref().unwrap();
        assert!(
            picker
                .items
                .iter()
                .any(|item| item.label.contains("host-anchor"))
        );
        assert!(
            picker
                .items
                .iter()
                .all(|item| !item.label.contains("client-only"))
        );

        assert!(!root.join("client-memory").exists());
        controller.state.editor.set_text("reload draft");
        Box::pin(controller.reload_resources()).await;
        assert_eq!(controller.state.editor.text(), "reload draft");
        assert!(controller.session.entries.is_empty());
        assert_eq!(controller.session.provider, "local");
        assert_eq!(controller.session.model, "test");
        assert_eq!(
            std::fs::read_to_string(root.join(".phi/settings.json")).unwrap(),
            content
        );
        let canonical = controller.agent_instance.transcript().await.unwrap();
        Box::pin(controller.rewind_session("missing-entry")).await;
        assert_eq!(controller.state.editor.text(), "reload draft");
        assert_eq!(controller.session.leaf_id, canonical.leaf_id);
        Box::pin(controller.rewind_session(&user_entry)).await;
        assert_eq!(controller.state.editor.text(), "rewind draft");
        assert!(controller.session.leaf_id.is_none());
        assert!(controller.session.entries.is_empty());
        assert_eq!(
            controller
                .agent_instance
                .transcript()
                .await
                .unwrap()
                .entries
                .len(),
            canonical.entries.len()
        );
        test_runtime
            .sessions
            .stop(
                agent.instance().id(),
                phi_sdk::lifecycle::SessionEndReason::Quit,
            )
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn resource_picker_configuration_preserves_existing_save_effects() {
        match std::env::var("PHI_TEST_PICKER_CONFIGURATION")
            .ok()
            .as_deref()
        {
            Some(mode) => characterize_picker_configuration(mode == "protected").await,
            None => {
                for mode in ["local", "protected"] {
                    run_picker_configuration_child(mode);
                }
            }
        }
    }

    fn run_picker_configuration_child(mode: &str) {
        let root = std::env::temp_dir().join(format!("phi-picker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "interactive::tests::resource_picker_configuration_preserves_existing_save_effects",
                "--nocapture",
            ])
            .env("PHI_TEST_PICKER_CONFIGURATION", mode)
            .env("PHI_CONFIG_DIR", root.join("config"))
            .env("PHI_AUTH_DIR", root.join("auth"))
            .env("PHI_SESSION_DIR", root.join("sessions"))
            .env("PHI_OFFLINE", "1")
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn characterize_picker_configuration(protected: bool) {
        let arguments = if protected {
            vec!["phi", "--rpc"]
        } else {
            vec!["phi"]
        };
        let cli = Cli::parse_from(arguments);
        crate::security::initialize(&cli).unwrap();
        crate::security::initialize_file_trust(true).unwrap();
        let path = crate::config::settings::settings_file_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"temperature":0.25,"modes":["legacy"]}"#).unwrap();
        let project = std::env::current_dir().unwrap().join(".phi/settings.json");
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        let content = r#"{"switches":[{"name":"project","provider":"local","model":"test"}]}"#;
        std::fs::write(&project, content).unwrap();
        let mut settings =
            Settings::default().merge_project(serde_json::from_str(content).unwrap());
        let session =
            crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
        let mut state = UiState::default();
        let (root, _, test_runtime) = crate::runtime::preparation::tests::session_test_runtime();
        let catalog = Arc::new(
            ModelCatalog::load(ModelCatalogOptions {
                store_path: root.join("store.json"),
                user_paths: vec![root.join("models.json")],
                offline: true,
            })
            .unwrap(),
        );
        let models = test_runtime.preparation.clone().initialize(
            &root,
            Arc::new(cli.clone()),
            settings.clone(),
            crate::config::SettingsManager::from_settings(
                &root,
                settings.clone(),
                Settings::default(),
            )
            .unwrap(),
            Vec::new(),
            catalog,
        );
        let mut picker_draft = models.picker_seed();
        characterize_switch_save(&path, &mut picker_draft, &mut state, &session, protected);
        assert!(settings.default_model.is_none());
        assert_eq!(
            settings.switch_by_name("project").unwrap().model.as_deref(),
            Some("test")
        );
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(std::fs::read_to_string(&project).unwrap(), content);
        Box::pin(characterize_switch_runtime(
            &path,
            &project,
            &mut settings,
            &mut picker_draft,
            &mut state,
        ))
        .await;
    }

    async fn characterize_switch_runtime(
        path: &std::path::Path,
        project: &std::path::Path,
        settings: &mut Settings,
        picker_draft: &mut SwitchSettings,
        state: &mut UiState,
    ) {
        std::fs::write(path, "{}").unwrap();
        let (root, policy, test_runtime) =
            crate::runtime::preparation::tests::session_test_runtime();
        let models = test_runtime.preparation.clone().initialize(
            &std::env::current_dir().unwrap(),
            Arc::new(Cli::parse_from(["phi"])),
            settings.clone(),
            crate::config::SettingsManager::load_for(&std::env::current_dir().unwrap()).unwrap(),
            Vec::new(),
            Arc::new(
                ModelCatalog::load(ModelCatalogOptions {
                    store_path: root.join("store.json"),
                    user_paths: vec![root.join("models.json")],
                    offline: true,
                })
                .unwrap(),
            ),
        );
        let mut session =
            crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
        session.working_dir = std::env::current_dir().unwrap().to_string_lossy().into();
        let workflows = crate::runtime::session::SessionActivation::new(
            test_runtime.sessions.clone(),
            test_runtime.preparation.clone(),
        )
        .unwrap();
        let agent = Box::pin(workflows.start_session(session, false))
            .await
            .unwrap();
        let mut attachment = AgentAttachment::new(
            &agent,
            test_runtime.sessions.session_access(agent.instance().id()),
            test_runtime.preparation.clone(),
        );
        let accepted = agent.current_runtime_view().await;
        let mut session = accepted.session;
        let mut capabilities = accepted.declarations.capabilities;
        let picker_draft = Rc::new(RefCell::new(picker_draft.clone()));
        let tasks = extensions::ExtensionTaskQueue::default();
        state.features = InteractiveFeatures::all_enabled();
        state.editor.set_text("selection draft");
        let mut controller = InteractiveController {
            memory: Some(&policy.memory_administration()),
            navigation: Some(&workflows),
            mcp_auth: Some(&policy.mcp_auth_diagnostics()),
            mcp_read_only: false,
            authentication: None,
            models: &mut model::ModelPicker::catalog(models.clone(), picker_draft.clone()),
            switches: &switch::SwitchPicker::new()
                .with_configuration(switch::SwitchEditor::new(models, picker_draft.clone())),
            sessions: &session_picker::SessionPicker::new(SessionSelection::Embedded(
                workflows.clone(),
            ))
            .with_deletion(session_picker::SessionDeletion::new(
                test_runtime.sessions.clone(),
            )),
            agent_instance: &mut attachment,
            session: &mut session,
            capabilities: &mut capabilities,
            extension_tasks: Some(&tasks),
            state,
        };
        controller
            .select_picker_value("switch:configure".into())
            .await;
        assert!(matches!(
            controller.state.picker.as_ref().unwrap().kind,
            state::PickerKind::SwitchConfigure
        ));
        controller
            .select_picker_value("switch:model:project:model:local:edited".into())
            .await;
        assert!(
            matches!(&controller.state.picker.as_ref().unwrap().kind, state::PickerKind::SwitchEdit { switch_name } if switch_name == "project")
        );
        assert_eq!(controller.session.model, "test");
        controller
            .select_picker_value("switch:delete:project".into())
            .await;
        assert_eq!(
            controller.state.picker_confirming_delete.as_deref(),
            Some("switch:delete:project")
        );
        assert!(picker_draft.borrow().switch_by_name("project").is_some());
        controller.select_picker_value("switch:back".into()).await;
        assert!(matches!(
            controller.state.picker.as_ref().unwrap().kind,
            state::PickerKind::SwitchSelect
        ));
        Box::pin(controller.select_picker_value("switch:project".into())).await;
        assert_eq!(controller.session.current_switch, "default");
        assert_eq!(controller.session.model, "test");
        assert_eq!(
            picker_draft
                .borrow()
                .switch_by_name("project")
                .unwrap()
                .model
                .as_deref(),
            Some("edited")
        );
        assert_eq!(controller.state.editor.text(), "selection draft");
        assert_configuration_notice(controller.state, NotifyKind::Error, "local/edited");
        controller
            .select_picker_value("switch:model:project:model:local:test".into())
            .await;
        Box::pin(controller.select_picker_value("switch:back:configure:project".into())).await;
        Box::pin(controller.select_picker_value("switch:project".into())).await;
        assert_eq!(controller.session.current_switch, "project");
        assert_eq!(controller.session.model, "test");
        assert_eq!(controller.state.editor.text(), "selection draft");
        let accepted = agent.current_runtime_view().await;
        assert_eq!(
            serde_json::to_value(&*controller.capabilities).unwrap(),
            serde_json::to_value(&accepted.declarations.capabilities).unwrap()
        );
        let generation = accepted.declarations.generation_id;
        picker_draft
            .borrow_mut()
            .switches
            .as_mut()
            .unwrap()
            .push(crate::config::SwitchConfig {
                name: "draft-only".into(),
                ..Default::default()
            });
        controller.state.editor.set_text("draft-cycle");
        Box::pin(controller.cycle_switch(1)).await;
        assert_configuration_notice(controller.state, NotifyKind::Error, "draft-only");
        assert_eq!(controller.state.editor.text(), "draft-cycle");
        assert_eq!(
            agent
                .current_runtime_view()
                .await
                .declarations
                .generation_id,
            generation
        );
        picker_draft.borrow_mut().switches.as_mut().unwrap().pop();
        Box::pin(controller.select_picker_value("switch:edit:project".into())).await;
        Box::pin(controller.handle_picker_action(UiAction::SetSwitchAlias {
            switch_name: "project".into(),
            alias: "edited-alias".into(),
        }))
        .await;
        let saved = std::fs::read(path).unwrap();
        let persisted: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        if let Some(switches) = persisted["switches"].as_array() {
            assert!(switches.iter().any(|switch| {
                switch["name"] == "project" && switch["alias"] == "edited-alias"
            }));
        } else {
            assert_configuration_notice(controller.state, NotifyKind::Warning, "read-only");
        }
        assert_eq!(
            agent
                .current_runtime_view()
                .await
                .declarations
                .generation_id,
            generation,
            "saving a field must not replace the runtime"
        );
        std::fs::remove_file(path).unwrap();
        std::fs::create_dir(path).unwrap();
        controller.state.editor.set_text("failed save draft");
        controller
            .handle_picker_action(UiAction::CycleSwitchField {
                value: "switch:set:project:thinking".into(),
                direction: 1,
            })
            .await;
        assert_eq!(controller.state.editor.text(), "failed save draft");
        assert_eq!(controller.session.current_switch, "project");
        assert_eq!(
            agent
                .current_runtime_view()
                .await
                .declarations
                .generation_id,
            generation,
            "multiple field edits must wait until leaving the configuration page"
        );
        Box::pin(controller.select_picker_value("switch:set:project:model".into())).await;
        Box::pin(controller.select_picker_value("switch:edit:project".into())).await;
        assert_eq!(
            agent
                .current_runtime_view()
                .await
                .declarations
                .generation_id,
            generation,
            "returning from the model subpage must not apply edits"
        );
        Box::pin(controller.select_picker_value("switch:back:configure:project".into())).await;
        let accepted = agent.current_runtime_view().await;
        assert_ne!(accepted.declarations.generation_id, generation);
        assert_eq!(
            accepted.declarations.capabilities.thinking_level.as_deref(),
            Some("minimal"),
            "leaving the configuration page applies edits despite a failed save"
        );
        let generation = accepted.declarations.generation_id;
        std::fs::remove_dir(path).unwrap();
        std::fs::write(path, &saved).unwrap();
        std::fs::remove_file(project).unwrap();
        controller.state.editor.set_text("preserved draft");
        Box::pin(controller.select_picker_value("switch:project".into())).await;
        assert_eq!(controller.state.editor.text(), "preserved draft");
        assert_eq!(controller.session.current_switch, "project");
        assert_eq!(controller.session.model, "test");
        assert_ne!(
            agent
                .current_runtime_view()
                .await
                .declarations
                .generation_id,
            generation
        );
        let catalog_options = crate::config::settings::model_catalog_options(true);
        let mut catalog: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("models.json")).unwrap()).unwrap();
        let descriptor = catalog["providers"]["local"].clone();
        use phi_sdk::providers::ProviderApi;
        for (provider, api) in [
            ("anthropic", ProviderApi::AnthropicMessages),
            ("deepseek", ProviderApi::DeepSeekChat),
            ("google", ProviderApi::GeminiGenerateContent),
            ("openai", ProviderApi::OpenAiResponses),
            ("openai-codex", ProviderApi::OpenAiCodexResponses),
            ("openrouter", ProviderApi::OpenAiCompletions),
        ] {
            catalog["providers"][provider] = descriptor.clone();
            catalog["providers"][provider]["api"] = serde_json::to_value(api).unwrap();
        }
        std::fs::write(
            &catalog_options.user_paths[0],
            serde_json::to_vec(&catalog).unwrap(),
        )
        .unwrap();
        let reloaded = r#"{"switches":[{"name":"project","provider":"local","model":"test","alias":"reloaded"}],"hooks":{"enabled":false}}"#;
        std::fs::write(project, reloaded).unwrap();
        controller.reload_resources().await;
        assert_configuration_notice(controller.state, NotifyKind::Info, "Resources reloaded");
        Box::pin(controller.select_picker_value("switch:project".into())).await;
        let accepted = agent.current_runtime_view().await;
        let switch_command = accepted
            .declarations
            .commands
            .iter()
            .find(|command| command.name == "switch")
            .unwrap();
        let choice = switch_command
            .arguments
            .as_ref()
            .unwrap()
            .values
            .iter()
            .find(|argument| argument.value == "project")
            .unwrap();
        assert_eq!(
            choice.alias.as_deref(),
            Some("reloaded"),
            "ordinary selection must retain reloaded definitions"
        );
        assert_eq!(std::fs::read_to_string(project).unwrap(), reloaded);
        assert_eq!(std::fs::read(path).unwrap(), saved);
        test_runtime
            .sessions
            .stop(
                agent.instance().id(),
                phi_sdk::lifecycle::SessionEndReason::Quit,
            )
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    fn characterize_switch_save(
        path: &std::path::Path,
        settings: &mut SwitchSettings,
        state: &mut UiState,
        session: &Session,
        protected: bool,
    ) {
        set_switch_model("project", "model:local:edited", state, session, settings);
        set_switch_alias("project", "alias", state, session, settings);
        assert_eq!(
            settings.switch_by_name("project").unwrap().model.as_deref(),
            Some("edited")
        );
        std::fs::write(
            path,
            r#"{"defaultModel":"external","temperature":0.75,"modes":["legacy"]}"#,
        )
        .unwrap();
        let before = std::fs::read_to_string(path).unwrap();
        save_switches(settings, state);
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(saved["temperature"], 0.75);
        assert_eq!(saved["defaultModel"], "external");
        if protected {
            assert_eq!(std::fs::read_to_string(path).unwrap(), before);
        } else {
            assert_eq!(saved["switches"][0]["name"], "project");
            assert_eq!(saved["switches"][0]["model"], "edited");
            assert_eq!(saved["switches"][0]["alias"], "alias");
            assert!(saved.get("modes").is_none());
        }
        characterize_configuration_save_failures(path, settings, state, protected);
    }

    fn characterize_configuration_save_failures(
        path: &std::path::Path,
        settings: &SwitchSettings,
        state: &mut UiState,
        protected: bool,
    ) {
        std::fs::remove_file(path).unwrap();
        std::fs::create_dir(path).unwrap();
        save_switches(settings, state);
        if protected {
            assert_configuration_notice(state, NotifyKind::Warning, "read-only");
        } else {
            assert_configuration_notice(state, NotifyKind::Error, "failed to save switches");
        }
        assert!(path.is_dir());
        assert_eq!(
            settings.switch_by_name("project").unwrap().model.as_deref(),
            Some("edited")
        );
        std::fs::remove_dir(path).unwrap();
        std::fs::write(path, "malformed").unwrap();
        save_switches(settings, state);
        let content = std::fs::read_to_string(path).unwrap();
        assert_eq!(content, "malformed");
        if protected {
            assert_configuration_notice(state, NotifyKind::Warning, "read-only");
        } else {
            assert_configuration_notice(state, NotifyKind::Error, "failed to save switches");
        }
    }

    fn assert_configuration_notice(state: &UiState, kind: NotifyKind, message: &str) {
        let BlockBody::Notify(notice) = &state.conversation.blocks.last().unwrap().block.body
        else {
            panic!("expected a configuration notification");
        };
        assert_eq!(notice.kind, kind, "{}", notice.message);
        assert!(notice.message.contains(message), "{}", notice.message);
    }

    struct CancellationUi {
        sessions: Arc<crate::runtime::SessionBindings>,
        attachment: AgentAttachment,
        events: tokio::sync::broadcast::Receiver<AgentEvent>,
        state: UiState,
        session: Session,
    }

    impl CancellationUi {
        async fn interrupt_turn(&mut self) {
            let id = self.state.conversation.active_turn_id().unwrap().to_owned();
            interrupt_turn(&self.attachment, &mut self.state, id).await;
        }

        async fn submit(&mut self, text: &str) {
            self.state.editor.clear();
            submit_prompt(
                phi_sdk::turn::TurnPrompt {
                    prompt: text.into(),
                    source: phi_sdk::lifecycle::UserPromptSubmitSource::Interactive,
                    injected_context: Vec::new(),
                    images: Vec::new(),
                    tool_policy: Default::default(),
                },
                text.into(),
                text.into(),
                &mut self.state,
                &mut self.session,
                &self.attachment,
                Some(phi_sdk::turn::SubmissionDispatch::FollowUp),
                None,
            )
            .await;
        }

        async fn drain_until(&mut self, ready: impl Fn(&Self) -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    drain_agent_events(
                        &self.attachment,
                        &mut self.events,
                        &mut self.state,
                        &mut self.session,
                    )
                    .await;
                    if ready(self) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }

        fn paint(&mut self) -> BuiltUiFrame {
            let mut target = RenderTarget::Main {
                state: &mut self.state,
                session: &self.session,
            };
            let built = build_ui_frame(
                &mut target,
                RenderArea {
                    width: 80,
                    height: Some(24),
                },
                &Theme::default(),
            );
            let mut painted = None;
            target
                .paint(built, |_, built| {
                    painted = Some(built);
                    Ok(())
                })
                .unwrap();
            painted.unwrap()
        }
    }

    async fn read_provider_request(listener: &TcpListener) -> TcpStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0; 4096];
            let count = stream.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0);
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(start) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..start]).to_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                if bytes.len() >= start + 4 + length {
                    return stream;
                }
            }
        }
    }

    async fn cancellation_provider(listener: TcpListener) {
        for text in ["partial output\n", "next answer\n"] {
            let mut stream = read_provider_request(&listener).await;
            let chunk = serde_json::json!({"id":"completion","model":"test","choices":[{
                "delta":{"content":text},"finish_reason":null
            }]});
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {chunk}\n\n"
            ).as_bytes()).await.unwrap();
            if text == "partial output\n" {
                let _ = stream.read(&mut [0; 1]).await;
            } else {
                let end = serde_json::json!({"id":"completion","model":"test","choices":[{
                    "delta":{},"finish_reason":"stop"
                }]});
                stream
                    .write_all(format!("data: {end}\n\ndata: [DONE]\n\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
    }

    async fn create_cancellation_ui(
        root: &std::path::Path,
        address: std::net::SocketAddr,
        history: usize,
    ) -> CancellationUi {
        create_test_ui(
            root,
            address,
            history,
            crate::AgentBuildOptions {
                no_tools: true,
                ..Default::default()
            },
        )
        .await
    }

    async fn create_test_ui(
        root: &std::path::Path,
        address: std::net::SocketAddr,
        history: usize,
        agent_options: crate::AgentBuildOptions,
    ) -> CancellationUi {
        let models = root.join("models.json");
        std::fs::write(
            &models,
            serde_json::json!({"providers":{"local":{
                "api":"openai-completions","baseUrl":format!("http://{address}/v1"),
                "models":{"test":{"contextWindow":128000}}
            }}})
            .to_string(),
        )
        .unwrap();
        let catalog = Arc::new(
            ModelCatalog::load(ModelCatalogOptions {
                store_path: root.join("catalog.json"),
                user_paths: vec![models],
                offline: true,
            })
            .unwrap(),
        );
        let resources = RuntimeResources::new(
            PhiRuntimeServices::new().model_catalog(catalog.clone()),
            Arc::new(ExtensionRuntime::load()),
            catalog.clone(),
            Sandbox::new(false, root.to_path_buf()).unwrap(),
        );
        let sessions = crate::runtime::SessionBindings::new(
            phi_sdk::agent_manager::AgentManager::new(),
            Arc::new(phi_sdk::workflow::WorkflowRuntime::default()),
        );
        let preparation =
            crate::runtime::RuntimePreparation::new(AgentRuntimeAssembler::new(resources));
        let cli = Cli::parse_from(["phi"]);
        let config: Settings =
            serde_json::from_str(r#"{"memory":{"enabled":false},"compact":{"enabled":false}}"#)
                .unwrap();
        let mut session =
            crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
        session.working_dir = root.to_string_lossy().into();
        let mut state = UiState::default();
        state.features.activities = true;
        state.conversation.blocks_expanded = Some(false);
        state
            .conversation
            .transcript_tail
            .set_history_budget(HistoryBudget {
                terminal_bytes: 400_000,
                ..Default::default()
            });
        for index in 0..history {
            let prompt = format!("previous prompt {index}\n{}", "history line\n".repeat(10));
            session.transcript.append_user_message(&prompt);
            state.conversation.push_text_block(BlockRole::User, prompt);
        }
        let agent_session = sessions
            .create(
                &preparation,
                session.clone(),
                RuntimeBuildOptions {
                    phi: PhiBuildOptions {
                        cli: &cli,
                        provider: "local",
                        model: "test",
                        runtime_cfg: config.runtime_config(&catalog),
                        context: phi_sdk::context::load(true),
                        agent_options,
                        hooks: Vec::new(),
                    },
                    instance: AgentInstanceBuildOptions::from_session(&session),
                },
                SessionStartReason::New,
                false,
            )
            .await
            .unwrap();
        let attachment = AgentAttachment::new(
            &agent_session,
            sessions.session_access(agent_session.instance().id()),
            preparation,
        );
        let events = attachment.subscribe();
        CancellationUi {
            sessions,
            attachment,
            events,
            state,
            session,
        }
    }

    #[tokio::test]
    async fn startup_input_precedes_terminal_steer() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

        let root = tempfile::tempdir_in("/tmp").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ui = create_cancellation_ui(root.path(), listener.local_addr().unwrap(), 0).await;
        std::fs::write(root.path().join("notes.md"), "attached startup notes").unwrap();
        let prompt = crate::cli::prepare_cli_turn(
            &["@notes.md".into(), "startup input".into()],
            root.path(),
            phi_sdk::lifecycle::UserPromptSubmitSource::Interactive,
        )
        .unwrap();
        let mut startup_turn = Some(prompt);
        let mut events = futures_util::stream::iter([Ok(Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))]);
        let RoundInput::Startup(prompt) =
            next_round_input(&mut startup_turn, &mut events, Duration::ZERO, None)
                .await
                .unwrap()
        else {
            panic!("startup input must precede a waiting Enter");
        };
        let text = prompt.prompt.clone();
        submit_prompt(
            prompt,
            text.clone(),
            text,
            &mut ui.state,
            &mut ui.session,
            &ui.attachment,
            None,
            None,
        )
        .await;
        ui.drain_until(|ui| ui.state.conversation.run_status_view().active)
            .await;
        let transcript = ui.attachment.transcript().await.unwrap();
        let saved = serde_json::to_string(&transcript.entries).unwrap();
        assert_eq!(saved.matches("startup input").count(), 1);
        assert!(saved.contains("attached startup notes"));
        ui.state.editor.insert("terminal steer");
        let RoundInput::Terminal(event) =
            next_round_input(&mut startup_turn, &mut events, Duration::ZERO, None)
                .await
                .unwrap()
        else {
            panic!("startup input must be consumed only once");
        };
        let UiAction::Submit {
            query_prompt,
            display,
            editor_submission: Some((_, dispatch)),
        } = handle_terminal_event(&mut ui.state, &mut None, &Default::default(), event).unwrap()
        else {
            panic!("waiting Enter must still reach the editor after startup admission");
        };
        submit_prompt(
            phi_sdk::turn::TurnPrompt {
                prompt: query_prompt.user_prompt.clone(),
                source: phi_sdk::lifecycle::UserPromptSubmitSource::Interactive,
                injected_context: query_prompt.injected_context,
                images: query_prompt.images,
                tool_policy: query_prompt.tool_policy,
            },
            display,
            query_prompt.user_prompt,
            &mut ui.state,
            &mut ui.session,
            &ui.attachment,
            Some(dispatch),
            None,
        )
        .await;
        assert_eq!(ui.state.queued_submissions.len(), 1);
        assert_eq!(ui.state.queued_submissions[0].prompt, "terminal steer");
        assert_eq!(
            ui.state.queued_submissions[0].dispatch,
            phi_sdk::turn::SubmissionDispatch::Steer
        );
        ui.interrupt_turn().await;
        ui.drain_until(|ui| {
            !ui.state.conversation.run_status_view().active
                && ui.state.queued_submissions.is_empty()
        })
        .await;
        let transcript = ui.attachment.transcript().await.unwrap();
        assert!(
            !serde_json::to_string(&transcript.entries)
                .unwrap()
                .contains("terminal steer")
        );
        ui.sessions
            .shutdown(phi_sdk::lifecycle::SessionEndReason::Quit)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn turn_summary_with_background_bash() {
        use phi_sdk::agent_instance::ExecutionStatus;

        for outcome in [
            ExecutionStatus::Completed,
            ExecutionStatus::Cancelled,
            ExecutionStatus::Failed,
        ] {
            check_bash_summary(outcome).await;
        }
    }

    async fn check_bash_summary(outcome: phi_sdk::agent_instance::ExecutionStatus) {
        use phi_sdk::agent_instance::{BashMode, BashStatus, ExecutionStatus};
        use serde_json::json;

        const BACKGROUND: &str = "deadline=$((SECONDS + 10)); while ! test -f release_background; do (( SECONDS < deadline )) || exit 124; sleep 0.01; done; printf background-result";
        const FOREGROUND: &str = "deadline=$((SECONDS + 10)); while ! test -f release_foreground; do (( SECONDS < deadline )) || exit 124; sleep 0.01; done; printf foreground-result";
        let root = std::env::temp_dir().join(format!("phi-bash-summary-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ui =
            create_test_ui(&root, listener.local_addr().unwrap(), 0, Default::default()).await;
        let call = move |index, id, command, mode| {
            let completion = if outcome == ExecutionStatus::Cancelled {
                "passive"
            } else {
                "resume"
            };
            json!({"index": index, "id": id, "type": "function", "function": {
                "name": "Bash", "arguments": json!({
                    "command": command, "background": mode == BashMode::Background, "completion": completion
                }).to_string()
            }})
        };
        let provider = tokio::spawn(async move {
            for (delta, reason) in [
                (
                    json!({"tool_calls": [call(0, "background", BACKGROUND, BashMode::Background)]}),
                    "tool_calls",
                ),
                (
                    json!({"tool_calls": [
                        call(0, "one", "printf one", BashMode::Foreground),
                        call(1, "two", "printf two", BashMode::Foreground),
                        call(2, "three", "printf three", BashMode::Foreground),
                        call(3, "foreground", FOREGROUND, BashMode::Foreground)
                    ]}),
                    "tool_calls",
                ),
                (json!({"content": "all results handled"}), "stop"),
            ] {
                let mut stream = read_provider_request(&listener).await;
                if reason == "stop" && outcome == ExecutionStatus::Failed {
                    let body = r#"{"error":{"message":"summary test provider failure"}}"#;
                    stream.write_all(format!(
                        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()
                    ).as_bytes()).await.unwrap();
                    break;
                }
                let chunk = json!({"id":"completion", "model":"test", "choices":[{
                    "delta": delta, "finish_reason": reason
                }]});
                let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                stream.write_all(format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()
                ).as_bytes()).await.unwrap();
            }
        });

        ui.submit("run the checks").await;
        ui.drain_until(|ui| {
            ui.attachment
                .snapshot()
                .bash_executions
                .iter()
                .any(|execution| {
                    execution.command == FOREGROUND && execution.status == BashStatus::Running
                })
        })
        .await;
        assert!(ui.state.conversation.run_active_projection());
        if outcome == ExecutionStatus::Cancelled {
            ui.interrupt_turn().await;
            ui.drain_until(|ui| {
                !ui.state.conversation.run_active_projection()
                    && ui
                        .attachment
                        .snapshot()
                        .bash_executions
                        .iter()
                        .any(|execution| {
                            execution.command == FOREGROUND
                                && execution.status == BashStatus::Stopped
                        })
            })
            .await;
            assert!(
                !provider.is_finished(),
                "interrupted turn must not call the model again"
            );
            provider.abort();
        }
        std::fs::write(root.join("release_background"), "").unwrap();
        ui.drain_until(|ui| {
            ui.attachment
                .snapshot()
                .bash_executions
                .iter()
                .any(|execution| {
                    execution.mode == BashMode::Background
                        && execution.status == BashStatus::Completed
                })
        })
        .await;
        if outcome == ExecutionStatus::Cancelled {
            assert!(provider.await.unwrap_err().is_cancelled());
        } else {
            std::fs::write(root.join("release_foreground"), "").unwrap();
            provider.await.unwrap();
        }
        ui.drain_until(|ui| !ui.state.conversation.run_active_projection())
            .await;

        let transcript = ui.attachment.transcript().await.unwrap();
        let entries = serde_json::to_string(&transcript.entries).unwrap();
        if outcome == ExecutionStatus::Completed {
            let feedback = entries
                .find("phi_sdk.bash_feedback")
                .expect("Bash feedback");
            let answer = entries.find("all results handled").expect("final answer");
            assert!(feedback < answer);
        }
        assert!(!entries.contains("cooked for"));
        let summary_count = |ui: &mut CancellationUi| {
            ui.paint()
                .frame
                .lines
                .iter()
                .filter(|line| line.text.contains("cooked for"))
                .count()
        };
        assert_eq!(summary_count(&mut ui), 1, "first paint: {outcome:?}");
        let notice = match outcome {
            ExecutionStatus::Cancelled => Some("Operation interrupted"),
            ExecutionStatus::Failed => Some("summary test provider failure"),
            _ => None,
        };
        if let Some(notice) = notice {
            assert_eq!(
                ui.paint()
                    .frame
                    .lines
                    .iter()
                    .filter(|line| line.text.contains(notice))
                    .count(),
                1,
                "original notice: {outcome:?}"
            );
        }
        assert_eq!(summary_count(&mut ui), 1, "ordinary repaint");

        ui.state.agent_recovery_pending = true;
        ui.drain_until(|ui| !ui.state.agent_recovery_pending).await;
        assert_eq!(summary_count(&mut ui), 1, "repaint after event recovery");

        materialize_transcript_snapshot(&mut ui.session, transcript);
        ui.state.rebuild_history(&ui.session);
        assert_eq!(summary_count(&mut ui), 0, "fresh history projection");

        ui.sessions
            .shutdown(phi_sdk::lifecycle::SessionEndReason::Quit)
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn shell_handoff_is_visible_without_entering_session_history() {
        use phi_sdk::agent_instance::{BashCompletion, BashMode, BashStatus};

        let root = std::env::temp_dir().join(format!("phi-shell-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ui =
            create_test_ui(&root, listener.local_addr().unwrap(), 0, Default::default()).await;
        let mut shell = commands::ShellCommands::default();
        let command = "while [ ! -f release ]; do sleep 0.01; done; seq 1 12";
        let history = ui.attachment.transcript().await.unwrap();
        shell
            .execute(
                command,
                &format!("! {command}"),
                &mut ui.state,
                &ui.attachment,
            )
            .await;
        assert_eq!(ui.state.conversation.blocks.len(), 1);
        let block = &ui.state.conversation.blocks[0].block;
        assert_eq!(block.title, "!");
        assert_eq!(
            block.input.as_deref(),
            Some(format!("[{command}]").as_str())
        );
        assert_eq!(block.output_preview, phi_tui::OutputPreview::Tail);
        assert!(block.is_collapsible());
        ui.drain_until(|ui| {
            ui.attachment
                .snapshot()
                .bash_executions
                .iter()
                .any(|execution| execution.is_shell() && execution.status == BashStatus::Running)
        })
        .await;
        let owner = ui.attachment.id().to_string();
        let id = ui.attachment.snapshot().bash_executions[0].id.clone();
        activities::background_bash(
            &ui.attachment,
            &owner,
            &id,
            BashCompletion::Passive,
            &mut ui.state,
        )
        .await;
        let active = ui.attachment.activities().await.unwrap();
        assert!(active.bash_executions.iter().any(|(_, execution)| {
            execution.id == id && execution.is_shell() && execution.mode == BashMode::Background
        }));
        // A pending Esc must not stop a shell handed off in the meantime.
        ui.attachment.stop_shell(id.clone()).await.unwrap();
        assert_eq!(
            ui.state.conversation.blocks[0].block.title_suffix[0].text(),
            " · background"
        );
        std::fs::write(root.join("release"), "").unwrap();
        ui.drain_until(|ui| {
            ui.attachment.snapshot().bash_executions[0].status == BashStatus::Completed
        })
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !shell.poll(&ui.attachment, &mut ui.state) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let frame = ui.paint();
        assert!(
            frame
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("+7 lines") && line.text.contains("expand"))
        );
        assert_eq!(
            serde_json::to_value(ui.attachment.transcript().await.unwrap().entries).unwrap(),
            serde_json::to_value(history.entries).unwrap()
        );
        ui.sessions
            .shutdown(phi_sdk::lifecycle::SessionEndReason::Quit)
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn parallel_bash_panel_handoff() {
        use phi_sdk::agent_instance::{BashCompletion, BashMode, BashStatus};

        const GATED_OUTPUT: &str = "sleep 0.01; printf ready; while [ ! -f release ]; do sleep 0.01; done; printf next; sleep 60";

        let root = std::env::temp_dir().join(format!("phi-bash-shortcut-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ui = create_test_ui(
            &root,
            listener.local_addr().unwrap(),
            0,
            crate::AgentBuildOptions::default(),
        )
        .await;
        let provider = tokio::spawn(async move {
            let mut stream = read_provider_request(&listener).await;
            let reply = serde_json::json!({"id":"completion","model":"test","choices":[{
                "delta":{"tool_calls":([0, 1].map(|index| serde_json::json!({
                    "index":index,"id":format!("bash-{index}"),"type":"function",
                    "function":{"name":"Bash","arguments":serde_json::json!({"command": if index == 0 { GATED_OUTPUT } else { "sleep 60" }, "completion": "passive"}).to_string()}
                }))) },
                "finish_reason":"tool_calls"
            }]});
            let body = format!("data: {reply}\n\ndata: [DONE]\n\n");
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()
            ).as_bytes()).await.unwrap();
            std::future::pending::<()>().await;
        });
        ui.submit("run both commands").await;
        ui.drain_until(|ui| {
            ui.attachment
                .snapshot()
                .bash_executions
                .iter()
                .filter(|execution| execution.status == BashStatus::Running)
                .count()
                == 2
        })
        .await;
        let before = ui.attachment.snapshot().bash_executions;
        assert_eq!(before.len(), 2);
        assert!(
            before
                .iter()
                .all(|execution| execution.mode == BashMode::Foreground)
        );
        ui.state.editor.replace_text("retained Bash draft");
        let phi_tui::InputOutcome::Action(UiAction::BackgroundRunningBash(completion)) =
            ui.state.runtime.dispatch_key(KeyInput::Ctrl('B'))
        else {
            panic!("expected Bash handoff shortcut");
        };
        activities::open_current_bash(
            &ui.attachment,
            ui.attachment.id().as_str(),
            completion,
            &mut ui.state,
        )
        .await;
        assert_eq!(ui.attachment.snapshot().bash_executions, before);
        assert!(ui.state.active_overlay.is_none());
        assert!(
            ui.attachment
                .activities()
                .await
                .unwrap()
                .bash_executions
                .is_empty()
        );
        assert!(ui.state.bash_views.is_empty());
        let theme = phi_tui::Theme::default();
        let lines =
            components::status::render(&ui.state, &phi_tui::RenderContext::width(120, &theme));
        assert!(
            lines
                .iter()
                .any(|line| line.text.contains("Background Bash · resume"))
        );
        let gated_index = before
            .iter()
            .position(|execution| execution.command == GATED_OUTPUT)
            .unwrap();
        if gated_index == 1 {
            ui.state.runtime.dispatch_key(KeyInput::Down);
        }
        let phi_tui::InputOutcome::Action(UiAction::BackgroundBash {
            owner,
            id,
            completion,
        }) = ui.state.runtime.dispatch_key(KeyInput::Enter)
        else {
            panic!("expected selected Bash handoff");
        };
        assert_eq!(id, before[gated_index].id);
        assert_eq!(completion, BashCompletion::Resume);
        let mut refresh = activities::TaskRefresh::default();
        refresh
            .settle(
                &ui.attachment,
                &mut ui.state,
                activities::TaskVisibility::Hidden,
            )
            .await;
        activities::background_bash(&ui.attachment, &owner, &id, completion, &mut ui.state).await;
        refresh
            .settle(
                &ui.attachment,
                &mut ui.state,
                activities::TaskVisibility::Hidden,
            )
            .await;
        assert_eq!(ui.state.bash_views.len(), 1);
        assert_eq!(ui.state.bash_views[0].execution.id, id);
        assert!(ui.state.active_overlay.is_none());
        assert!(
            !components::status::render(&ui.state, &phi_tui::RenderContext::width(120, &theme))
                .iter()
                .any(|line| line.text.contains("Background Bash"))
        );
        let after = ui.attachment.snapshot().bash_executions;
        assert_eq!(after.len(), 2);
        for execution in &after {
            assert_eq!(execution.status, BashStatus::Running);
            if execution.id == id {
                assert_eq!(execution.completion, BashCompletion::Resume);
            }
            assert_eq!(
                execution.mode,
                if execution.id == id {
                    BashMode::Background
                } else {
                    BashMode::Foreground
                }
            );
        }
        overlays::open_tasks(&mut ui.state);
        let overlays::ActiveOverlay::Tasks(panel) = ui
            .state
            .runtime
            .widget(ui.state.active_overlay.unwrap())
            .unwrap()
        else {
            panic!("expected managed commands overlay");
        };
        assert_eq!(
            panel
                .render_lines(120, 24)
                .iter()
                .filter(|line| line.text.contains("[bash]"))
                .count(),
            1
        );
        let gated = ui
            .state
            .bash_views
            .iter()
            .find(|view| view.execution.command == GATED_OUTPUT)
            .unwrap()
            .clone();
        activities::open_bash_output(
            &ui.attachment,
            &gated.owner,
            &gated.execution.id,
            &mut ui.state,
        )
        .await;
        std::fs::write(root.join("release"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                refresh.poll(&ui.attachment, &mut ui.state, activities::TaskVisibility::Hidden).await;
                if ui.state.active_overlay.is_some_and(|handle| {
                    matches!(ui.state.runtime.widget(handle), Some(overlays::ActiveOverlay::BashDetails(panel)) if panel.output == "readynext")
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }).await.expect("Bash output notifications must refresh the open detail view");
        activities::stop_bash(&ui.attachment, &owner, &id, &mut ui.state).await;
        let remaining = before.iter().find(|execution| execution.id != id).unwrap();
        activities::open_current_bash(
            &ui.attachment,
            ui.attachment.id().as_str(),
            phi_sdk::agent_instance::BashCompletion::Passive,
            &mut ui.state,
        )
        .await;
        assert!(ui.state.bash_selector.is_some());
        activities::stop_bash(&ui.attachment, &owner, &remaining.id, &mut ui.state).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                refresh
                    .poll(
                        &ui.attachment,
                        &mut ui.state,
                        activities::TaskVisibility::Hidden,
                    )
                    .await;
                if ui.state.bash_selector.is_none()
                    && ui.state.bash_views.iter().any(|view| {
                        view.execution.id == id && view.execution.status == BashStatus::Stopped
                    })
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("foreground selector closes and stopped background Bash stays visible");
        assert_eq!(ui.state.bash_views.len(), 1);
        assert_eq!(ui.state.editor.text(), "retained Bash draft");
        ui.sessions
            .shutdown(phi_sdk::lifecycle::SessionEndReason::Quit)
            .await
            .unwrap();
        provider.abort();
        let _ = provider.await;
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn idle_refresh_skips_render() {
        const REFRESH_WITH_MARGIN: Duration = Duration::from_millis(1100);

        let root = std::path::PathBuf::from("/tmp")
            .join(format!("phi-idle-activities-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ui = create_cancellation_ui(&root, listener.local_addr().unwrap(), 0).await;
        let mut refresh = activities::TaskRefresh::default();
        refresh
            .poll(
                &ui.attachment,
                &mut ui.state,
                activities::TaskVisibility::Hidden,
            )
            .await;
        tokio::time::sleep(REFRESH_WITH_MARGIN).await;
        let changed = refresh
            .poll(
                &ui.attachment,
                &mut ui.state,
                activities::TaskVisibility::Hidden,
            )
            .await;
        ui.sessions
            .shutdown(phi_sdk::lifecycle::SessionEndReason::Quit)
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(!changed);
    }

    #[tokio::test]
    async fn task_refresh_is_passive_and_rejects_outgoing_session_reads() {
        async fn wait_for_tasks(
            refresh: &mut activities::TaskRefresh,
            attachment: &AgentAttachment,
            state: &mut UiState,
            expected: &str,
        ) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    refresh
                        .poll(attachment, state, activities::TaskVisibility::Visible)
                        .await;
                    state.tasks.expanded = true;
                    if state
                        .tasks
                        .progress_lines(160)
                        .iter()
                        .any(|line| line.text.contains(expected))
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        let root = std::path::PathBuf::from(format!("/tmp/phi-task-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("incoming")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut outgoing = create_cancellation_ui(&root, listener.local_addr().unwrap(), 0).await;
        let incoming =
            create_cancellation_ui(&root.join("incoming"), listener.local_addr().unwrap(), 0).await;
        let mut paths = Vec::new();
        for (ui, subject) in [
            (&outgoing, "Outgoing review"),
            (&incoming, "Incoming review"),
        ] {
            let session = ui.attachment.session().await.unwrap();
            let directory = crate::config::settings::phi_path()
                .join("tasks")
                .join(session.task_list_id.as_deref().unwrap());
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("1.json"), serde_json::to_vec(&serde_json::json!({
                "id": "1", "subject": subject, "description": "Inspect work", "status": "in_progress",
                "owner": {"instance_id": ui.attachment.id()}, "blocked_by": [], "metadata": {}
            })).unwrap()).unwrap();
            paths.push(directory);
        }
        outgoing.state.editor.replace_text("retained task draft");
        let mut refresh = activities::TaskRefresh::default();
        refresh
            .poll(
                &outgoing.attachment,
                &mut outgoing.state,
                activities::TaskVisibility::Visible,
            )
            .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let changed = refresh
                    .poll(
                        &outgoing.attachment,
                        &mut outgoing.state,
                        activities::TaskVisibility::Hidden,
                    )
                    .await;
                assert!(!changed, "hidden checklist reads must not request paint");
                if !outgoing.state.tasks.progress_lines(160).is_empty() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        wait_for_tasks(
            &mut refresh,
            &outgoing.attachment,
            &mut outgoing.state,
            "Outgoing review",
        )
        .await;
        overlays::open_tasks(&mut outgoing.state);
        let mut subagents = SubagentProjection::default();
        let mut opening = activities::AgentDetailOpener::default();
        opening.start(
            "unrelated-instance".into(),
            activities::AgentOpenSource::Checklist,
            &outgoing.attachment,
            &mut subagents,
            &mut outgoing.state,
        );
        opening
            .settle(&outgoing.attachment, &mut subagents, &mut outgoing.state)
            .await;
        assert!(activities::tasks_open(&outgoing.state));
        assert!(subagents.active_subagent().is_none());
        opening.start(
            outgoing.attachment.id().as_str().into(),
            activities::AgentOpenSource::Checklist,
            &outgoing.attachment,
            &mut subagents,
            &mut outgoing.state,
        );
        assert!(!activities::tasks_open(&outgoing.state));
        refresh
            .poll(
                &outgoing.attachment,
                &mut outgoing.state,
                activities::TaskVisibility::Visible,
            )
            .await;
        std::fs::write(paths[0].join("1.json"), b"invalid").unwrap();
        overlays::open_tasks(&mut outgoing.state);
        wait_for_tasks(
            &mut refresh,
            &outgoing.attachment,
            &mut outgoing.state,
            "Tasks not refreshed",
        )
        .await;
        assert!(
            outgoing
                .state
                .tasks
                .progress_lines(160)
                .iter()
                .any(|line| line.text.contains("Outgoing review"))
        );
        activities::close_tasks(&mut outgoing.state);
        refresh
            .poll(
                &outgoing.attachment,
                &mut outgoing.state,
                activities::TaskVisibility::Visible,
            )
            .await;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths[0].join(".lock"))
            .unwrap();
        lock.lock().unwrap();
        overlays::open_tasks(&mut outgoing.state);
        tokio::time::timeout(
            Duration::from_millis(100),
            refresh.poll(
                &outgoing.attachment,
                &mut outgoing.state,
                activities::TaskVisibility::Visible,
            ),
        )
        .await
        .unwrap();
        tokio::task::yield_now().await;
        refresh
            .poll(
                &incoming.attachment,
                &mut outgoing.state,
                activities::TaskVisibility::Visible,
            )
            .await;
        assert!(!activities::tasks_open(&outgoing.state));
        assert!(outgoing.state.tasks.progress_lines(160).is_empty());
        drop(lock);
        wait_for_tasks(
            &mut refresh,
            &incoming.attachment,
            &mut outgoing.state,
            "Incoming review",
        )
        .await;
        assert!(
            outgoing
                .state
                .tasks
                .progress_lines(160)
                .iter()
                .all(|line| !line.text.contains("Outgoing"))
        );
        assert_eq!(outgoing.state.editor.text(), "retained task draft");
        assert!(outgoing.state.conversation.blocks.is_empty());
        for ui in [&outgoing, &incoming] {
            assert!(ui.attachment.transcript().await.unwrap().entries.is_empty());
            assert_eq!(
                ui.attachment.snapshot().status,
                phi_sdk::agent_instance::AgentInstanceStatus::Idle
            );
            ui.sessions
                .stop(
                    ui.attachment.id(),
                    phi_sdk::lifecycle::SessionEndReason::Quit,
                )
                .await
                .unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn esc_then_continue_preserves_content_identity_and_retained_history() {
        for history in [0, 250] {
            let root = std::path::PathBuf::from(format!(
                "/tmp/phi-cancellation-ui-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut ui =
                create_cancellation_ui(&root, listener.local_addr().unwrap(), history).await;
            let provider = tokio::spawn(cancellation_provider(listener));
            ui.paint();
            // Reserve headroom after retirement so new notices do not require budget eviction.
            ui.state
                .conversation
                .transcript_tail
                .set_history_budget(HistoryBudget::default());
            ui.state.notify(NotifyKind::Info, "previous notice");
            ui.submit("first prompt").await;
            ui.drain_until(|ui| ui.state.conversation.live_assistant_block().is_some())
                .await;
            ui.submit("queued follow-up").await;
            ui.state.editor.replace_text("retained draft");
            let before = ui.paint();
            let ids = ui
                .state
                .conversation
                .blocks
                .iter()
                .map(|block| block.id)
                .collect::<Vec<_>>();
            let assistant = ui.state.conversation.live_assistant_block().unwrap();
            if history > 0 {
                assert!(ids.len() < history);
            }

            ui.interrupt_turn().await;
            assert_eq!(
                ui.state.conversation.live_assistant_block(),
                Some(assistant)
            );
            ui.drain_until(|ui| !ui.state.conversation.run_active_projection())
                .await;
            let cancelled = ui.paint();
            assert_eq!(cancelled.first_block(), before.first_block());
            assert!(!cancelled.replace_history);
            assert_eq!(
                ui.state.conversation.blocks[..ids.len()]
                    .iter()
                    .map(|block| block.id)
                    .collect::<Vec<_>>(),
                ids
            );
            assert!(
                ui.state
                    .conversation
                    .blocks
                    .iter()
                    .any(|block| block.id == assistant
                        && matches!(
                            &block.block.body, BlockBody::Text(text) if text == "partial output\n"
                        ))
            );
            assert!(ui.state.conversation.live_run.is_none());
            assert!(!ui.state.agent_recovery_pending);
            assert!(ui.state.queued_submissions.is_empty());
            assert_eq!(ui.state.editor.text(), "queued follow-up\n\nretained draft");

            ui.submit("continue").await;
            ui.drain_until(|ui| {
                !ui.state.conversation.run_active_projection()
                    && ui.state.conversation.blocks.iter().any(|block| {
                        matches!(
                            &block.block.body, BlockBody::Text(text) if text == "next answer\n"
                        )
                    })
            })
            .await;
            let continued = ui.paint();
            assert_eq!(continued.first_block(), before.first_block());
            assert!(!continued.replace_history);
            assert_eq!(ui.state.conversation.blocks_expanded, Some(false));
            assert!(ui.state.conversation.blocks.iter().any(|block| matches!(
                &block.block.body, BlockBody::Notify(notice) if notice.message == "previous notice"
            )));
            assert_eq!(ui.state.conversation.blocks.iter().filter(|block| matches!(
                &block.block.body, BlockBody::Styled(lines) if lines[0].text == "Operation interrupted"
            )).count(), 1);
            let transcript = ui.attachment.transcript().await.unwrap();
            assert!(transcript.entries.iter().any(|entry| matches!(
                &entry.kind, crate::session::TranscriptEntryKind::Message {
                    message: crate::session::AgentMessage::Assistant { stop_reason, .. }
                } if stop_reason == "aborted"
            )));
            ui.state.agent_recovery_pending = true;
            ui.drain_until(|ui| !ui.state.agent_recovery_pending).await;
            assert!(ui.state.conversation.blocks.iter().any(|block| matches!(
                &block.block.body, BlockBody::Text(text) if text == "partial output\n"
            )));
            assert!(ui.state.conversation.blocks.iter().any(|block| matches!(
                &block.block.body, BlockBody::Notify(notice) if notice.message == "previous notice"
            )));
            assert!(ui.state.conversation.live_run.is_none());
            let recovered = ui.paint();
            let recovered_ids = ui
                .state
                .conversation
                .blocks
                .iter()
                .map(|block| block.id)
                .collect::<Vec<_>>();
            ui.state
                .conversation
                .push_text_block(BlockRole::User, "continue after recovery");
            let appended = ui.paint();
            assert_eq!(appended.first_block(), recovered.first_block());
            assert!(!appended.replace_history);
            assert_eq!(
                ui.state.conversation.blocks[..recovered_ids.len()]
                    .iter()
                    .map(|block| block.id)
                    .collect::<Vec<_>>(),
                recovered_ids
            );
            ui.sessions
                .stop(
                    ui.attachment.id(),
                    phi_sdk::lifecycle::SessionEndReason::Quit,
                )
                .await
                .unwrap();
            provider.await.unwrap();
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn failed_abort_preserves_live_routes_queue_and_editor() {
        let root = std::path::PathBuf::from(format!(
            "/tmp/phi-cancellation-failure-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut ui = create_cancellation_ui(&root, listener.local_addr().unwrap(), 0).await;
        ui.sessions
            .stop(
                ui.attachment.id(),
                phi_sdk::lifecycle::SessionEndReason::Quit,
            )
            .await
            .unwrap();
        ui.state.conversation.project_main_run_started();
        let block = ui
            .state
            .conversation
            .append_live_assistant("retained output");
        ui.state.editor.replace_text("retained draft");
        ui.state
            .queued_submissions
            .push_back(state::QueuedSubmissionView {
                submission_id: "pending".into(),
                prompt: "accepted text".into(),
                display: "display text".into(),
                editor_prompt: "original input".into(),
                dispatch: phi_sdk::turn::SubmissionDispatch::FollowUp,
            });

        interrupt_turn(&ui.attachment, &mut ui.state, "unavailable-turn".into()).await;

        assert!(ui.state.conversation.run_active_projection());
        assert_eq!(ui.state.conversation.live_assistant_block(), block);
        assert_eq!(ui.state.queued_submissions.len(), 1);
        assert_eq!(ui.state.editor.text(), "retained draft");
        assert!(
            matches!(&ui.state.conversation.blocks.last().unwrap().block.body,
                BlockBody::Notify(notice) if notice.kind == NotifyKind::Error && notice.message.starts_with("failed to cancel run:")
            )
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

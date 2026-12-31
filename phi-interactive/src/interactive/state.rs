use phi_tui::{
    EditorState, NotifyKind, PickerState as TuiPickerState, RenderContext, SelectMenuState,
    StyledLine, TuiRuntime, Widget, WidgetHandle,
};
use std::collections::{HashMap, VecDeque};

#[cfg(test)]
use super::components::conversation::project_transcript_message;
use super::components::conversation::{self, ConversationSource, ConversationView};
use super::components::format::text_from_user_blocks;
use super::components::input::{InputSurfaceHandle, UiAction, key_bindings, mount_input_surface};
use super::components::mentions::MentionState;
use super::components::panel::activities::{
    BashSelector, BashView, TaskProgress, TasksOverlayResume,
};
use super::components::permission::InteractionWidget;
use super::components::status::WorkflowStatusView;
use super::overlays::ActiveOverlay;
use crate::commands::SlashCommand;
use crate::runtime::attachment::AgentCapabilities;
#[cfg(test)]
use crate::session::ContentBlock;
use crate::session::{AgentMessage, Session, TranscriptEntryKind};
#[cfg(test)]
use phi_sdk::transcript::{ImageSource, UserContentBlock};
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum PickerKind {
    #[default]
    Generic,
    Login,
    Model,
    Resume,
    Rewind,
    SwitchSelect,
    RuntimeSwitch,
    SwitchConfigure,
    SwitchEdit {
        switch_name: String,
    },
    SwitchName,
    SwitchModel {
        switch_name: String,
    },
}

pub(crate) type PickerState = TuiPickerState<PickerKind>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelCatalogNotice {
    pub(crate) kind: NotifyKind,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubagentStatus {
    Running,
    Success,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubagentView {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) alias: Option<String>,
    pub(crate) mode: Option<phi_sdk::agent_manager::DelegationMode>,
    pub(crate) status: SubagentStatus,
}

impl From<&crate::session::SubagentChildLink> for SubagentView {
    fn from(link: &crate::session::SubagentChildLink) -> Self {
        use crate::session::SubagentOutcome;
        let status = match &link.outcome {
            SubagentOutcome::Running => SubagentStatus::Running,
            SubagentOutcome::Finished {
                is_error: false, ..
            } => SubagentStatus::Success,
            SubagentOutcome::Finished { is_error: true, .. } => SubagentStatus::Failed,
            SubagentOutcome::Cancelled => SubagentStatus::Cancelled,
            SubagentOutcome::Interrupted => SubagentStatus::Interrupted,
        };
        Self {
            id: link.child_agent_id.clone(),
            name: link.display_name(),
            alias: link.alias.clone(),
            mode: link.mode,
            status,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MenuKind {
    Switch,
    Other,
}

#[derive(Debug, Clone)]
pub(crate) struct QueuedSubmissionView {
    pub(crate) submission_id: phi_sdk::turn::SubmissionId,
    // SDK-accepted prompt projected only after canonical prompt commit.
    pub(crate) prompt: String,
    // Compact editor representation used only for queue chrome.
    pub(crate) display: String,
    // Original expanded prompt restored when cancelled or withdrawn for editing.
    pub(crate) editor_prompt: String,
    pub(crate) dispatch: phi_sdk::turn::SubmissionDispatch,
}

// Screen view model for interactive TUI.
// Source of truth: AgentInstance owns behavior, Transcript owns history,
// ToolRegistry owns capabilities. UiState only owns render projection and
// transient interaction state such as input, focus, menus, overlays, and live views.
pub(crate) struct UiState {
    pub(super) keymap: super::keybindings::UserKeymap,
    pub(super) features: super::assembly::InteractiveFeatures,
    pub(crate) runtime: TuiRuntime<UiAction>,
    pub(crate) input_surface: InputSurfaceHandle,
    pub(crate) active_overlay: Option<WidgetHandle<ActiveOverlay>>,
    pub(crate) active_menu: Option<MenuKind>,
    pub(super) conversation: ConversationView,
    pub(super) painted_conversation: Option<ConversationSource>,
    pub(super) pending_paint: Option<super::render::PaintReceipt>,
    pub(crate) editor: EditorState,
    pub(crate) mcp_status: Option<String>,
    pub(super) tasks: TaskProgress,
    pub(super) agent_recovery_pending: bool,
    pub(super) recovered_declarations: Option<crate::runtime::RuntimeDeclarations>,
    pub(crate) slash_commands: Vec<SlashCommand>,
    pub(crate) slash_menu: SelectMenuState,
    pub(crate) model_arguments: Vec<crate::commands::CommandArgument>,
    pub(crate) argument_hint: super::components::input::ArgumentHintState,
    pub(crate) queued_submissions: VecDeque<QueuedSubmissionView>,
    pub(crate) file_mentions: MentionState,
    pub(super) workspace: Option<crate::runtime::WorkspaceView>,
    pub(crate) naming_switch: bool,
    pub(crate) active_thinking_level: Option<String>,
    pub(super) editor_border_color: Option<phi_tui::ThemeColor>,
    pub(crate) compact_enabled: Option<bool>,
    pub(super) auto_compact_window: Option<u64>,
    pub(crate) picker: Option<PickerState>,
    pub(super) rewind_search: super::components::picker::session::RewindSearch,
    pub(crate) model_catalog_notice: Option<ModelCatalogNotice>,
    pub(crate) picker_confirming_delete: Option<String>,
    pub(crate) interaction: Option<WidgetHandle<InteractionWidget>>,
    pub(super) bash_selector: Option<WidgetHandle<BashSelector>>,
    pub(crate) subagent_views: Vec<SubagentView>,
    pub(super) activity_agents: Vec<SubagentView>,
    pub(super) bash_views: Vec<BashView>,
    pub(super) shell_foreground: Option<String>,
    pub(super) workflows: WorkflowStatusView,
    pub(super) tasks_resume: Option<TasksOverlayResume>,
}

impl UiState {
    pub(super) fn install_capabilities(&mut self, capabilities: &AgentCapabilities) {
        let bindings =
            super::extensions::compile(&self.keymap, &capabilities.extension_keybindings);
        self.runtime
            .set_key_bindings(self.features.bindings(bindings.resolver));
        if !bindings.diagnostics.is_empty() {
            self.notify(NotifyKind::Warning, bindings.diagnostics.join("\n"));
        }
        self.active_thinking_level = capabilities
            .resolved_thinking_level
            .map(|level| level.as_str().to_owned());
        self.editor_border_color = capabilities
            .editor_border_color
            .map(phi_tui::ThemeColor::Rgb);
        self.compact_enabled = capabilities.compact_enabled;
        self.auto_compact_window = capabilities.auto_compact_window;
    }

    pub(super) fn interaction_lines(&self, context: &RenderContext<'_>) -> Option<Vec<StyledLine>> {
        self.interaction
            .and_then(|handle| self.runtime.widget(handle))
            .map(|widget| widget.render(context))
    }

    pub(super) fn notify(&mut self, kind: NotifyKind, message: impl Into<String>) {
        self.conversation.notify(kind, message);
    }

    pub(crate) fn reconcile_pending_submissions(
        &mut self,
        pending_ids: &[phi_sdk::turn::SubmissionId],
    ) {
        self.queued_submissions
            .retain(|input| pending_ids.contains(&input.submission_id));
    }

    pub(super) fn recover_history(&mut self, session: &Session) {
        self.conversation.recover_history(session);
        self.restore_history_interaction(session);
    }

    #[cfg(test)]
    pub(super) fn rebuild_history(&mut self, session: &Session) {
        self.conversation.rebuild_history(session);
        self.restore_history_interaction(session);
    }

    fn restore_history_interaction(&mut self, session: &Session) {
        self.subagent_views.clear();
        self.activity_agents.clear();
        for entry in session.current_branch() {
            if let TranscriptEntryKind::Message {
                message: AgentMessage::User { content },
            } = &entry.kind
                && let Some(text) = text_from_user_blocks(content)
            {
                self.editor.add_to_history(text);
            }
        }
    }

    pub(crate) fn project_run_cancelled(&mut self) {
        self.conversation.project_run_cancelled();
        let prompts = self
            .queued_submissions
            .drain(..)
            .map(|input| input.editor_prompt)
            .collect();
        self.prepend_prompts_to_editor(prompts);
    }

    pub(super) fn queued_in_dispatch_order(&self) -> impl Iterator<Item = &QueuedSubmissionView> {
        use phi_sdk::turn::SubmissionDispatch;
        [SubmissionDispatch::Steer, SubmissionDispatch::FollowUp]
            .into_iter()
            .flat_map(|dispatch| {
                self.queued_submissions
                    .iter()
                    .filter(move |input| input.dispatch == dispatch)
            })
    }

    pub(super) fn restore_queued_to_editor(&mut self, ids: &[phi_sdk::turn::SubmissionId]) -> bool {
        if ids.is_empty() {
            return false;
        }
        let prompts = self
            .queued_in_dispatch_order()
            .filter(|input| ids.contains(&input.submission_id))
            .map(|input| input.editor_prompt.clone())
            .collect::<Vec<_>>();
        if prompts.is_empty() {
            return false;
        }
        self.queued_submissions
            .retain(|input| !ids.contains(&input.submission_id));
        self.file_mentions.close();
        self.slash_menu.close();
        self.prepend_prompts_to_editor(prompts);
        true
    }

    fn prepend_prompts_to_editor(&mut self, prompts: Vec<String>) {
        if prompts.is_empty() {
            return;
        }
        let mut queued = prompts.join("\n\n");
        let draft = self.editor.text();
        if !draft.is_empty() {
            queued.push_str("\n\n");
            queued.push_str(&draft);
        }
        self.editor.replace_text(queued);
    }

    pub(crate) fn close_picker(&mut self) {
        self.picker = None;
        self.rewind_search = Default::default();
        self.picker_confirming_delete = None;
        self.active_menu = None;
    }

    pub(crate) fn open_picker(&mut self, kind: MenuKind, picker: PickerState) {
        self.rewind_search = Default::default();
        self.active_menu = Some(kind);
        self.picker = Some(picker);
    }
}

impl Default for UiState {
    fn default() -> Self {
        let mut state = Self::new();
        state.runtime.set_key_bindings(key_bindings());
        state.focus_editor();
        state
    }
}

impl UiState {
    fn new() -> Self {
        let mut runtime = TuiRuntime::default();
        let input_surface = mount_input_surface(&mut runtime);
        Self::with_runtime(runtime, input_surface)
    }

    fn with_runtime(runtime: TuiRuntime<UiAction>, input_surface: InputSurfaceHandle) -> Self {
        Self {
            features: super::assembly::InteractiveFeatures::default(),
            keymap: Default::default(),
            runtime,
            input_surface,
            active_overlay: None,
            active_menu: None,
            conversation: ConversationView::default(),
            painted_conversation: None,
            pending_paint: None,
            editor: EditorState::default(),
            mcp_status: None,
            tasks: TaskProgress::default(),
            agent_recovery_pending: false,
            recovered_declarations: None,
            slash_commands: Vec::new(),
            slash_menu: SelectMenuState::default(),
            argument_hint: Default::default(),
            queued_submissions: VecDeque::new(),
            file_mentions: MentionState::default(),
            workspace: None,
            naming_switch: false,
            active_thinking_level: None,
            editor_border_color: None,
            compact_enabled: None,
            auto_compact_window: None,
            picker: None,
            rewind_search: Default::default(),
            model_catalog_notice: None,
            model_arguments: Vec::new(),
            picker_confirming_delete: None,
            interaction: None,
            bash_selector: None,
            subagent_views: Vec::new(),
            activity_agents: Vec::new(),
            bash_views: Vec::new(),
            shell_foreground: None,
            workflows: WorkflowStatusView::default(),
            tasks_resume: None,
        }
    }

    pub(super) fn restore_session(
        &mut self,
        session: &Session,
        capabilities: &AgentCapabilities,
        commands: Vec<SlashCommand>,
        tool_display_names: HashMap<String, String>,
    ) {
        // The terminal outlives the session. Only unmount session-owned widgets.
        let mut runtime = std::mem::take(&mut self.runtime);
        if let Some(handle) = self.active_overlay {
            runtime.remove_widget(handle);
        }
        if let Some(handle) = self.interaction {
            runtime.remove_widget(handle);
        }
        if let Some(handle) = self.bash_selector {
            runtime.remove_widget(handle);
        }
        *self = Self {
            features: self.features,
            keymap: std::mem::take(&mut self.keymap),
            ..Self::with_runtime(runtime, self.input_surface)
        };
        self.install_session(session, capabilities, commands, tool_display_names);
        self.runtime.request_immediate_render();
    }

    fn install_session(
        &mut self,
        session: &Session,
        capabilities: &AgentCapabilities,
        commands: Vec<SlashCommand>,
        tool_display_names: HashMap<String, String>,
    ) {
        self.slash_commands = commands;
        self.file_mentions =
            MentionState::for_directory(std::path::Path::new(session.working_dir.as_str()));
        self.conversation = ConversationView::with_resources(
            session,
            tool_display_names,
            self.features.thinking_blocks,
        );
        self.install_capabilities(capabilities);
        self.focus_editor();
        self.restore_history_interaction(session);
        self.conversation.project_history(session);
    }

    fn focus_editor(&mut self) {
        self.input_surface.activate(
            &mut self.runtime,
            super::components::input::InputSurfaceKind::Editor,
            phi_tui::InputContext::Editor,
        );
    }
}

pub(crate) fn state_from_session(
    features: super::assembly::InteractiveFeatures,
    session: &Session,
    capabilities: &AgentCapabilities,
    commands: Vec<SlashCommand>,
    tool_display_names: HashMap<String, String>,
    keymap: super::keybindings::UserKeymap,
) -> UiState {
    let mut state = UiState {
        features,
        keymap,
        ..UiState::new()
    };
    state.install_session(session, capabilities, commands, tool_display_names);
    state
}

pub(super) fn push_user_message(state: &mut UiState, prompt: &str) {
    conversation::push_user_message(&mut state.conversation, prompt);
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest::proptest! {
        #[test]
        fn queue_restoration_preserves_originals_and_drafts(
            inputs in proptest::collection::vec((proptest::bool::ANY, proptest::bool::ANY), 0..20),
            draft in proptest::sample::select(vec!["", "  ", "\n", " \n ", "current\ndraft"]),
        ) {
            use phi_sdk::turn::SubmissionDispatch;
            let mut state = UiState::default();
            state.conversation.project_main_run_started();
            state.editor.replace_text(draft);
            let mut withdrawn_ids = Vec::new();
            for (index, (steer, withdraw)) in inputs.iter().enumerate() {
                let id = index.to_string();
                if *withdraw { withdrawn_ids.push(id.clone()); }
                state.queued_submissions.push_back(QueuedSubmissionView {
                    submission_id: id,
                    prompt: format!("expanded {index}"),
                    display: format!("compact {index}"),
                    editor_prompt: format!("original {index}\ncontent"),
                    dispatch: if *steer { SubmissionDispatch::Steer } else { SubmissionDispatch::FollowUp },
                });
            }
            let mut expected = Vec::new();
            for steer in [true, false] {
                for (index, (is_steer, withdraw)) in inputs.iter().enumerate() {
                    if *is_steer == steer && *withdraw { expected.push(format!("original {index}\ncontent")); }
                }
            }
            let expected_text = if expected.is_empty() { draft.to_string() } else {
                if !draft.is_empty() { expected.push(draft.into()); }
                expected.join("\n\n")
            };
            proptest::prop_assert_eq!(state.restore_queued_to_editor(&withdrawn_ids), !withdrawn_ids.is_empty());
            proptest::prop_assert_eq!(state.editor.text(), expected_text.as_str());
            let remaining_ids = inputs.iter().enumerate()
                .filter(|(_, (_, withdraw))| !withdraw)
                .map(|(index, _)| index.to_string())
                .collect::<Vec<_>>();
            proptest::prop_assert_eq!(
                state.queued_submissions.iter().map(|input| input.submission_id.clone()).collect::<Vec<_>>(),
                remaining_ids,
            );
            proptest::prop_assert!(state.conversation.run_active_projection());
            proptest::prop_assert!(state.conversation.blocks.is_empty());
            proptest::prop_assert!(!state.restore_queued_to_editor(&withdrawn_ids));
            proptest::prop_assert_eq!(state.editor.text(), expected_text.as_str());
            let mut cancelled = inputs.iter().enumerate()
                .filter(|(_, (_, withdraw))| !withdraw)
                .map(|(index, _)| format!("original {index}\ncontent"))
                .collect::<Vec<_>>();
            if !expected_text.is_empty() { cancelled.push(expected_text); }
            state.project_run_cancelled();
            proptest::prop_assert!(state.queued_submissions.is_empty());
            proptest::prop_assert_eq!(state.editor.text(), cancelled.join("\n\n"));
            proptest::prop_assert!(!state.conversation.run_active_projection());
        }
    }

    #[test]
    fn outcome_delivery_is_not_displayed_but_parent_response_is() {
        let mut state = UiState::default();
        let mut calls = HashMap::new();
        let outcome = AgentMessage::Agent {
            content: vec![ContentBlock::Text {
                metadata: None,
                text: "private child result".into(),
            }],
        };
        project_transcript_message(&mut state.conversation, &outcome, &mut calls);
        project_transcript_message(&mut state.conversation, &outcome, &mut calls);
        assert!(state.conversation.blocks.is_empty());
        let parent = AgentMessage::Assistant {
            execution: Default::default(),
            turn_id: None,
            content: vec![ContentBlock::Text {
                metadata: None,
                text: "parent response".into(),
            }],
            provider: "test".into(),
            api: None,
            model: "test".into(),
            switch: None,
            usage: Default::default(),
            stop_reason: "stop".into(),
            error_message: None,
        };
        project_transcript_message(&mut state.conversation, &parent, &mut calls);
        assert_eq!(state.conversation.blocks.len(), 1);
        assert!(
            matches!(&state.conversation.blocks[0].block.body, phi_tui::BlockBody::Text(text) if text == "parent response")
        );
    }

    #[test]
    fn replay_tool_result_only_updates_matching_call() {
        let mut state = UiState::default();
        let mut tool_calls = HashMap::new();
        let call = |id: &str| ContentBlock::ToolCall {
            metadata: None,
            invalid_arguments: None,
            id: id.into(),
            provider_call_id: Some(id.into()),
            provider_item_id: None,
            name: "Read".into(),
            args: serde_json::json!({}),
        };
        project_transcript_message(
            &mut state.conversation,
            &AgentMessage::Assistant {
                execution: Default::default(),
                turn_id: None,
                content: vec![call("first"), call("second")],
                provider: "test".into(),
                api: None,
                model: "test".into(),
                switch: None,
                usage: Default::default(),
                stop_reason: "stop".into(),
                error_message: None,
            },
            &mut tool_calls,
        );
        assert_eq!(
            state.conversation.blocks[0].tool_call_id.as_deref(),
            Some("first")
        );
        assert_eq!(
            state.conversation.blocks[1].tool_call_id.as_deref(),
            Some("second")
        );
        let result = |id: &str, text: &str| AgentMessage::ToolResult {
            tool_call_id: id.into(),
            provider_call_id: None,
            provider_item_id: None,
            tool_name: "Read".into(),
            content: vec![ContentBlock::Text {
                metadata: None,
                text: text.into(),
            }],
            is_error: false,
            details: None,
        };
        project_transcript_message(
            &mut state.conversation,
            &result("unknown", "orphan"),
            &mut tool_calls,
        );
        project_transcript_message(
            &mut state.conversation,
            &result("first", "matched"),
            &mut tool_calls,
        );
        assert!(
            matches!(&state.conversation.blocks[0].block.body, phi_tui::BlockBody::Output(text) if text == "matched")
        );
        assert!(
            matches!(&state.conversation.blocks[1].block.body, phi_tui::BlockBody::Output(text) if text.is_empty())
        );
        assert!(
            matches!(&state.conversation.blocks[2].block.body, phi_tui::BlockBody::Text(text) if text == "orphan")
        );
    }

    #[test]
    fn usage_stats_refresh_together_from_canonical_history() {
        let mut session = crate::session::new(
            "openai-codex",
            "gpt-test",
            128_000,
            &std::env::current_dir().unwrap(),
        );
        session.append_assistant_message(
            Default::default(),
            None,
            vec![ContentBlock::Text {
                metadata: None,
                text: "done".into(),
            }],
            "openai-codex".into(),
            phi_sdk::providers::ProviderApi::OpenAiCodexResponses,
            "gpt-test".into(),
            phi_sdk::transcript::Usage {
                input: 100,
                output: 20,
                total_tokens: 125,
                cost: 0.0,
                cache_read: 5,
                cache_write: 0,
            },
            "stop".into(),
        );
        let mut view =
            ConversationView::with_resources(&session, HashMap::new(), Default::default());
        let initial = view.usage;
        assert_eq!(
            initial.context_tokens,
            session.transcript.estimated_context_tokens()
        );
        assert_eq!(initial.context_window, 128_000);
        assert!(!view.refresh_usage(&session, &session.transcript));
        let branch = session.transcript.leaf_id.clone().unwrap();
        session.append_assistant_message(
            Default::default(),
            None,
            vec![ContentBlock::Text {
                metadata: None,
                text: "next".into(),
            }],
            "openai-codex".into(),
            phi_sdk::providers::ProviderApi::OpenAiCodexResponses,
            "gpt-test".into(),
            phi_sdk::transcript::Usage {
                input: 50,
                output: 10,
                cache_read: 2,
                cost: 0.25,
                ..Default::default()
            },
            "stop".into(),
        );
        assert!(view.refresh_usage(&session, &session.transcript));
        assert_eq!(
            view.usage.context_tokens,
            session.transcript.estimated_context_tokens()
        );
        assert_eq!(view.usage.input, 150);
        assert_eq!(view.usage.output, 30);
        assert_eq!(view.usage.cache_read, 7);
        assert_eq!(view.usage.cost, 0.25);
        let appended = view.usage;
        assert!(!view.refresh_usage(&session, &session.transcript));
        assert_eq!(view.usage, appended);

        session.transcript.select_branch(Some(&branch)).unwrap();
        assert!(view.refresh_usage(&session, &session.transcript));
        assert_eq!(view.usage.context_tokens, initial.context_tokens);
        assert_eq!(view.usage.input, appended.input);
        assert_eq!(view.usage.cost, appended.cost);

        session.model = "other-model".into();
        session.context_window = 64_000;
        assert!(view.refresh_usage(&session, &session.transcript));
        assert_eq!(view.usage.context_window, 64_000);
        assert_eq!(view.usage.context_tokens, initial.context_tokens);

        let mut replacement =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        replacement.append_user_message("new session");
        assert!(view.refresh_usage(&replacement, &replacement.transcript));
        assert_eq!(view.usage.input, 0);
        assert_eq!(view.usage.cost, 0.0);
        assert_eq!(view.usage.context_window, 1_000);
        assert_eq!(
            view.usage.context_tokens,
            replacement.transcript.estimated_context_tokens()
        );
    }

    #[test]
    fn projects_mixed_user_content_as_joined_blocks() {
        let mut state = UiState::default();
        let content = vec![
            UserContentBlock::Text {
                text: "inspect".into(),
            },
            UserContentBlock::Image {
                source: ImageSource::Url {
                    url: "https://example.com/image.png".into(),
                    mime_type: Some("image/png".into()),
                },
            },
        ];

        conversation::push_user_content(&mut state.conversation, &content);

        assert_eq!(state.conversation.blocks.len(), 2);
        assert_eq!(
            state.conversation.blocks[0].group_id,
            state.conversation.blocks[1].group_id
        );
        assert!(matches!(
            &state.conversation.blocks[0].block.body,
            phi_tui::BlockBody::Text(text) if &**text == "inspect"
        ));
        assert!(matches!(
            state.conversation.blocks[1].block.body,
            phi_tui::BlockBody::Image(_)
        ));
    }

    #[test]
    fn projects_skill_and_custom_command_as_collapsed_blocks() {
        let mut state = UiState::default();

        let skill = "<skill name=\"commit\" location=\"/skills/commit/SKILL.md\">\ninstructions\n</skill>\n\nfix this";
        let command = "<command name=\"review\">\nreview src/main.rs\n</command>";
        push_user_message(&mut state, skill);
        push_user_message(&mut state, command);

        assert_eq!(state.conversation.blocks[0].block.title, "[skill] commit");
        assert!(!state.conversation.blocks[0].block.is_expanded());
        assert!(matches!(
            state.conversation.blocks[0].block.body,
            phi_tui::BlockBody::Prompt(_)
        ));
        assert!(matches!(
            state.conversation.blocks[1].block.body,
            phi_tui::BlockBody::Text(ref text) if text == "fix this"
        ));
        assert_eq!(state.conversation.blocks[2].block.title, "[command] review");
        assert!(!state.conversation.blocks[2].block.is_expanded());
    }
}

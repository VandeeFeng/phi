use phi_tui::{
    CodingFrame, RenderArea, RenderContext, RenderProgress, StyledLine, Theme, ThemeColor,
    TranscriptRenderRequest, TuiRenderer, TuiRuntime, Widget,
};

use super::agent::SubagentProjection;
use super::components::conversation::fullscreen::FullscreenView;
use super::components::conversation::{ConversationSource, ConversationView};
use super::components::footer::SessionFooter;
use super::components::input::{UiAction, render_editor, render_menu};
use super::components::status;
use super::state::UiState;
use crate::runtime::attachment::AgentAttachment;
use crate::session::Session;

pub(super) async fn render_if_due(
    renderer: &mut TuiRenderer,
    subagents: &mut SubagentProjection,
    state: &mut UiState,
    session: &Session,
    attachment: &AgentAttachment,
    fullscreen: Option<&mut FullscreenView>,
) -> anyhow::Result<()> {
    state.runtime.terminal_resized()?;
    if state.runtime.render_due() {
        render_current_target(renderer, subagents, state, session, attachment, fullscreen).await
    } else if state.runtime.render_pending() {
        subagents
            .render_target(state, session)
            .continue_paint(|runtime| runtime.continue_render(renderer))
    } else {
        Ok(())
    }
}

pub(super) fn render_fullscreen(
    view: &mut FullscreenView,
    subagents: &mut SubagentProjection,
    state: &mut UiState,
    session: &Session,
) -> anyhow::Result<()> {
    if super::fullscreen_modal_active(state) {
        view.mouse(None);
    }
    let area = state.runtime.render_area()?;
    let height = area.height.unwrap_or_default();
    let theme = Theme::default();
    let mut target = subagents.render_target(state, session);
    let budget = target.terminal().features.history_budget;
    let mut chrome = if view.is_transcript() {
        phi_tui::Frame {
            lines: vec![StyledLine::new(
                "Transcript · j/k scroll · {/} prompt · g/G ends · [ scrollback · v editor · esc back",
                ThemeColor::Accent,
            ).fit(area.width)],
            ..Default::default()
        }
    } else {
        let revision = target.terminal().runtime.render_revision();
        let source = target.conversation().source().clone();
        view.chat_chrome(&source, area, revision, || {
            let mut frame = build_chrome(&mut target, area, &theme).compose(area.width);
            let first = frame.lines.len().saturating_sub(height);
            frame.lines.drain(..first);
            frame.cursor = frame.cursor.and_then(|cursor| {
                Some(phi_tui::Cursor {
                    row: cursor.row.checked_sub(first)?,
                    col: cursor.col,
                })
            });
            frame
        })
    };
    let available = height.saturating_sub(chrome.lines.len());
    let conversation = target.conversation();
    let request = transcript_request(conversation, area);
    let mut lines = view.visible_lines(conversation, request, available, budget);
    lines.resize_with(available, || StyledLine::new("", ThemeColor::Default));
    lines.append(&mut chrome.lines);
    chrome.lines = lines;
    chrome.cursor = chrome.cursor.map(|cursor| phi_tui::Cursor {
        row: cursor.row + available,
        col: cursor.col,
    });
    target
        .terminal()
        .runtime
        .render_fullscreen_frame(area, chrome, &theme)
}

pub(super) fn export_transcript(
    view: &FullscreenView,
    subagents: &mut SubagentProjection,
    state: &mut UiState,
    session: &Session,
) -> anyhow::Result<Vec<StyledLine>> {
    let area = state.runtime.render_area()?;
    let mut target = subagents.render_target(state, session);
    let budget = target.terminal().features.history_budget;
    let conversation = target.conversation();
    Ok(view.expanded_transcript(conversation, transcript_request(conversation, area), budget))
}

pub(super) async fn render_current_target(
    renderer: &mut TuiRenderer,
    subagents: &mut SubagentProjection,
    state: &mut UiState,
    session: &Session,
    attachment: &AgentAttachment,
    fullscreen: Option<&mut FullscreenView>,
) -> anyhow::Result<()> {
    if state.features.extensions {
        let _ = attachment.extension_ui_rendered().await;
    }
    match fullscreen {
        Some(view) => render_fullscreen(view, subagents, state, session),
        None => paint_classic(renderer, subagents, state, session, FramePaint::Cooperative),
    }
}

pub(super) fn render_classic(
    renderer: &mut TuiRenderer,
    subagents: &mut SubagentProjection,
    state: &mut UiState,
    session: &Session,
) -> anyhow::Result<()> {
    paint_classic(renderer, subagents, state, session, FramePaint::Synchronous)
}

#[derive(Clone, Copy)]
enum FramePaint {
    Synchronous,
    Cooperative,
}

fn paint_classic(
    renderer: &mut TuiRenderer,
    subagents: &mut SubagentProjection,
    state: &mut UiState,
    session: &Session,
    mode: FramePaint,
) -> anyhow::Result<()> {
    let area = state.runtime.render_area()?;
    let theme = Theme::default();
    let mut target = subagents.render_target(state, session);
    let built = build_ui_frame(&mut target, area, &theme);
    let invalidate = built.replace_history
        && target
            .terminal()
            .pending_paint
            .as_ref()
            .is_none_or(|pending| pending.source != built.receipt.source);
    target.paint_step(built, |runtime, built| {
        renderer.set_history(built.history);
        if invalidate {
            renderer.invalidate_history();
        }
        match mode {
            FramePaint::Synchronous => runtime
                .render_owned_frame(renderer, area, built.frame, &theme)
                .map(|()| RenderProgress::Complete),
            FramePaint::Cooperative => {
                runtime.render_owned_frame_step(renderer, area, built.frame, &theme)
            }
        }
    })
}

pub(super) struct BuiltUiFrame {
    receipt: PaintReceipt,
    pub(super) frame: phi_tui::Frame,
    pub(super) replace_history: bool,
    pub(super) history: phi_tui::HistorySnapshot,
}

#[cfg(test)]
impl BuiltUiFrame {
    pub(super) fn first_block(&self) -> Option<u64> {
        self.receipt.first
    }
}

#[derive(Clone)]
pub(super) struct PaintReceipt {
    source: ConversationSource,
    revision: u64,
    first: Option<u64>,
    retire: Option<u64>,
}

pub(super) enum RenderTarget<'a> {
    Main {
        state: &'a mut UiState,
        session: &'a Session,
    },
    Subagent {
        conversation: &'a mut ConversationView,
        session: &'a Session,
        compact_enabled: Option<bool>,
        terminal: &'a mut UiState,
    },
}

impl RenderTarget<'_> {
    #[cfg(test)]
    pub(super) fn session(&self) -> &Session {
        match self {
            Self::Main { session, .. } | Self::Subagent { session, .. } => session,
        }
    }

    fn terminal(&mut self) -> &mut UiState {
        match self {
            Self::Main { state, .. } => state,
            Self::Subagent { terminal, .. } => terminal,
        }
    }

    #[cfg(test)]
    pub(super) fn paint(
        &mut self,
        built: BuiltUiFrame,
        paint: impl FnOnce(&mut TuiRuntime<UiAction>, BuiltUiFrame) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.paint_step(built, |runtime, built| {
            paint(runtime, built).map(|()| RenderProgress::Complete)
        })
    }

    fn paint_step(
        &mut self,
        built: BuiltUiFrame,
        paint: impl FnOnce(&mut TuiRuntime<UiAction>, BuiltUiFrame) -> anyhow::Result<RenderProgress>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.conversation().source() == &built.receipt.source,
            "prepared frame belongs to another conversation"
        );
        let receipt = built.receipt.clone();
        match paint(&mut self.terminal().runtime, built)? {
            RenderProgress::Pending => self.terminal().pending_paint = Some(receipt),
            RenderProgress::Complete => self.acknowledge_paint(receipt),
        }
        Ok(())
    }

    fn continue_paint(
        &mut self,
        paint: impl FnOnce(&mut TuiRuntime<UiAction>) -> anyhow::Result<RenderProgress>,
    ) -> anyhow::Result<()> {
        let source = self.conversation().source().clone();
        if self
            .terminal()
            .pending_paint
            .as_ref()
            .is_none_or(|pending| pending.source != source)
        {
            self.terminal().runtime.request_immediate_render();
            return Ok(());
        }
        if paint(&mut self.terminal().runtime)? == RenderProgress::Complete {
            let receipt = self
                .terminal()
                .pending_paint
                .take()
                .expect("pending paint has a receipt");
            self.acknowledge_paint(receipt);
        }
        Ok(())
    }

    fn acknowledge_paint(&mut self, receipt: PaintReceipt) {
        self.conversation().acknowledge_history_render(
            receipt.revision,
            receipt.first,
            receipt.retire,
        );
        self.terminal().painted_conversation = Some(receipt.source);
        self.terminal().pending_paint = None;
    }

    pub(super) fn conversation(&mut self) -> &mut ConversationView {
        match self {
            Self::Main { state, .. } => &mut state.conversation,
            Self::Subagent { conversation, .. } => conversation,
        }
    }
}

pub(super) fn build_ui_frame(
    target: &mut RenderTarget<'_>,
    area: RenderArea,
    theme: &Theme,
) -> BuiltUiFrame {
    if let Some(budget) = target.terminal().features.history_budget {
        target
            .conversation()
            .transcript_tail
            .set_history_budget(budget);
    }
    let chrome = build_chrome(target, area, theme);
    let mut built = finish_ui_frame(target.conversation(), chrome, area);
    // The first paint must preserve pre-existing terminal content and scrollback.
    // Only switching an already painted conversation requires history replacement.
    let terminal = target.terminal();
    built.replace_history |= terminal
        .pending_paint
        .as_ref()
        .map(|pending| &pending.source)
        .or(terminal.painted_conversation.as_ref())
        .is_some_and(|source| source != &built.receipt.source);
    built
}

fn build_chrome(target: &mut RenderTarget<'_>, area: RenderArea, theme: &Theme) -> CodingFrame {
    let context = RenderContext::new(area, theme);
    match target {
        RenderTarget::Main { state, session } => main_chrome(state, session, area, theme),
        RenderTarget::Subagent {
            conversation,
            session,
            compact_enabled,
            terminal,
        } => child_chrome(
            conversation,
            session,
            *compact_enabled,
            &context,
            super::workspace::git_branch(terminal, session),
            terminal.bash_selector_lines(&context).unwrap_or_default(),
        ),
    }
}

#[cfg(test)]
fn build_main_ui_frame(
    state: &mut UiState,
    session: &Session,
    area: RenderArea,
    theme: &Theme,
) -> BuiltUiFrame {
    let chrome = main_chrome(state, session, area, theme);
    finish_ui_frame(&mut state.conversation, chrome, area)
}

fn main_chrome(
    state: &mut UiState,
    session: &Session,
    area: RenderArea,
    theme: &Theme,
) -> CodingFrame {
    let width = area.width;
    let (editor_lines, editor_cursor) =
        render_editor(state, &session.current_switch.to_string(), width, theme);
    let status = status::render(state, &RenderContext::new(area, theme));
    let (menu, menu_cursor) = render_menu(state, width, theme);
    let footer_lines = SessionFooter {
        session,
        git_branch: super::workspace::git_branch(state, session),
        usage: &state.conversation.usage,
        compact_enabled: state.compact_enabled,
        auto_compact_window: state.auto_compact_window,
        thinking_level: state.active_thinking_level.as_deref(),
        mcp_status: state.mcp_status.as_deref(),
    }
    .render(&RenderContext::width(width, theme));

    CodingFrame {
        status,
        editor: editor_lines,
        menu,
        footer: footer_lines,
        editor_cursor,
        menu_cursor,
        ..CodingFrame::default()
    }
}

fn child_chrome(
    conversation: &mut ConversationView,
    session: &Session,
    compact_enabled: Option<bool>,
    context: &RenderContext<'_>,
    git_branch: Option<&str>,
    mut inline_status: Vec<StyledLine>,
) -> CodingFrame {
    let width = context.area.width;
    let footer_lines = SessionFooter {
        session,
        git_branch,
        usage: &conversation.usage,
        compact_enabled,
        auto_compact_window: None,
        thinking_level: session.thinking_level.as_deref(),
        mcp_status: None,
    }
    .render(context);
    inline_status.extend(conversation.run_status_view().render(width));
    inline_status.push(StyledLine::new(String::new(), ThemeColor::Default).fit(width));
    CodingFrame {
        status: inline_status,
        footer: footer_lines,
        ..CodingFrame::default()
    }
}

fn finish_ui_frame(
    state: &mut ConversationView,
    mut coding_frame: CodingFrame,
    area: RenderArea,
) -> BuiltUiFrame {
    let width = area.width;
    let transcript = state.materialize(transcript_request(state, area));

    coding_frame.transcript = transcript.lines;
    coding_frame.transcript_origin = transcript.logical_origin;
    let frame = coding_frame.compose(width);
    BuiltUiFrame {
        receipt: PaintReceipt {
            source: state.source().clone(),
            revision: transcript.history_revision,
            first: transcript.first_block,
            retire: transcript.retire_before,
        },
        frame,
        replace_history: transcript.history_revision != state.painted_history_revision,
        history: transcript.history,
    }
}

fn transcript_request(state: &ConversationView, area: RenderArea) -> TranscriptRenderRequest {
    TranscriptRenderRequest {
        width: area.width,
        row_budget: paint_tail_rows(area.height),
        projection_revision: state.projection_revision,
        theme_revision: 0,
        expansion_key_hint: Some("ctrl+o"),
        text_expansion_row_limit: state
            .blocks_expanded
            .is_none()
            .then(|| area.height.unwrap_or(24).saturating_div(3).max(1)),
    }
}

fn paint_tail_rows(height: Option<usize>) -> usize {
    const MIN_PAINT_ROWS: usize = 128;
    const MAX_PAINT_ROWS: usize = 1_024;
    const PAINT_OVERSCAN: usize = 3;
    height
        .unwrap_or(MIN_PAINT_ROWS)
        .saturating_mul(PAINT_OVERSCAN)
        .clamp(MIN_PAINT_ROWS, MAX_PAINT_ROWS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history_frame(state: &mut UiState, height: usize) -> BuiltUiFrame {
        let session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        build_ui_frame(
            &mut RenderTarget::Main {
                state,
                session: &session,
            },
            RenderArea {
                width: 80,
                height: Some(height),
            },
            &Theme::default(),
        )
    }

    #[test]
    fn agent_mode_hint_is_dim_inline_without_moving_cursor() {
        for input in ["@reviewer ", "@审查 ", "@a-very-long-reviewer-name "] {
            let mut state = UiState::default();
            state.editor.set_text(input);
            let session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
            for width in [80, 18] {
                let baseline = build_main_ui_frame(
                    &mut state,
                    &session,
                    RenderArea {
                        width,
                        height: Some(24),
                    },
                    &Theme::default(),
                );
                state.file_mentions.suggest_mode(input);
                let built = build_main_ui_frame(
                    &mut state,
                    &session,
                    RenderArea {
                        width,
                        height: Some(24),
                    },
                    &Theme::default(),
                );
                assert_eq!(built.frame.cursor, baseline.frame.cursor);
                let line = built
                    .frame
                    .lines
                    .iter()
                    .find(|line| {
                        line.segments
                            .iter()
                            .any(|segment| segment.text().starts_with('['))
                    })
                    .unwrap();
                assert!(line.segments.iter().any(|segment| {
                    segment.text().starts_with('[') && segment.color() == ThemeColor::Dim
                }));
                if width == 80 {
                    assert_eq!(line.text.trim_end(), format!("{input}[-f | -b]"));
                }
                assert_eq!(state.editor.text(), input);
                assert!(render_menu(&state, width, &Theme::default()).0.is_empty());
                state.file_mentions.close();
            }
        }
    }

    #[test]
    fn only_completed_matching_paints_acknowledge_history() {
        let session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        let mut terminal = UiState::default();
        assert!(!history_frame(&mut terminal, 24).replace_history);
        let mut child = ConversationView::default();
        for view in [&mut terminal.conversation, &mut child] {
            view.transcript_tail
                .set_history_budget(phi_tui::HistoryBudget {
                    terminal_bytes: 10_000,
                    ..Default::default()
                });
            for index in 0..20 {
                view.push_text_block(phi_tui::BlockRole::Assistant, format!("group {index}"));
            }
            view.push_image_block(
                phi_tui::BlockRole::Assistant,
                phi_tui::ImageBlock::fallback("image"),
            );
        }
        let build = |target: &mut RenderTarget<'_>| {
            build_ui_frame(
                target,
                RenderArea {
                    width: 80,
                    height: Some(24),
                },
                &Theme::default(),
            )
        };
        let main_blocks = terminal.conversation.blocks.len();
        let child_blocks = child.blocks.len();
        let first_child_block = child.blocks[0].id;
        let foreign_frame = {
            let mut target = RenderTarget::Main {
                state: &mut terminal,
                session: &session,
            };
            let built = build(&mut target);
            assert!(!built.replace_history, "initial paint preserves scrollback");
            let first = target.conversation().blocks[0].id;
            assert!(built.receipt.retire.is_some_and(|id| id > first));
            target
                .paint_step(built, |_, _| Ok(RenderProgress::Pending))
                .unwrap();
            assert_eq!(target.conversation().blocks.len(), main_blocks);
            assert!(!target.conversation().buffer_initialized);
            assert!(target.terminal().painted_conversation.is_none());
            build(&mut target)
        };
        let child_revision = {
            let mut target = RenderTarget::Subagent {
                conversation: &mut child,
                session: &session,
                compact_enabled: None,
                terminal: &mut terminal,
            };
            let render_revision = target.terminal().runtime.render_revision();
            target
                .continue_paint(|_| panic!("must not advance the main replay through the child"))
                .unwrap();
            assert!(target.terminal().runtime.render_revision() > render_revision);
            assert!(target.terminal().runtime.render_due());
            let main_revision = foreign_frame.receipt.revision;
            assert!(
                target
                    .paint(foreign_frame, |_, _| panic!("wrong-source paint"))
                    .is_err()
            );
            let built = build(&mut target);
            assert_eq!(built.receipt.revision, main_revision);
            assert!(
                built.replace_history,
                "switching away from a pending source"
            );
            assert!(
                built
                    .receipt
                    .retire
                    .is_some_and(|id| id > first_child_block)
            );
            assert!(
                target
                    .paint(built, |_, _| anyhow::bail!("paint failed"))
                    .is_err()
            );
            assert!(!target.conversation().buffer_initialized);
            assert_eq!(target.conversation().painted_history_revision, 0);
            assert_eq!(target.conversation().blocks.len(), child_blocks);
            let retry = build(&mut target);
            assert!(retry.replace_history);
            let revision = retry.receipt.revision;
            target
                .paint_step(retry, |_, _| Ok(RenderProgress::Pending))
                .unwrap();
            assert!(!target.conversation().buffer_initialized);
            assert_eq!(target.conversation().blocks.len(), child_blocks);
            revision
        };
        {
            let mut target = RenderTarget::Main {
                state: &mut terminal,
                session: &session,
            };
            target
                .continue_paint(|_| panic!("must not advance the child replay through main"))
                .unwrap();
            assert!(build(&mut target).replace_history);
            assert!(!target.conversation().buffer_initialized);
            assert_eq!(target.conversation().blocks.len(), main_blocks);
        }
        {
            let mut target = RenderTarget::Subagent {
                conversation: &mut child,
                session: &session,
                compact_enabled: None,
                terminal: &mut terminal,
            };
            target
                .continue_paint(|_| Ok(RenderProgress::Pending))
                .unwrap();
            assert!(
                target
                    .continue_paint(|_| anyhow::bail!("replay flush failed"))
                    .is_err()
            );
            assert!(!target.conversation().buffer_initialized);
            assert_eq!(target.conversation().blocks.len(), child_blocks);
            target
                .continue_paint(|_| Ok(RenderProgress::Complete))
                .unwrap();
            assert!(target.conversation().buffer_initialized);
            assert_eq!(
                target.conversation().painted_history_revision,
                child_revision
            );
            assert!(target.conversation().blocks.len() < child_blocks);
            assert!(target.terminal().pending_paint.is_none());
            assert!(!build(&mut target).replace_history);
        }
        assert!(!terminal.conversation.buffer_initialized);
        assert_eq!(terminal.conversation.blocks.len(), main_blocks);
        {
            let mut target = RenderTarget::Main {
                state: &mut terminal,
                session: &session,
            };
            let returned = build(&mut target);
            assert!(
                returned.replace_history,
                "switching away from a completed source"
            );
            target.paint(returned, |_, _| Ok(())).unwrap();
            assert!(!build(&mut target).replace_history);
        }
        child = ConversationView::default();
        child.push_image_block(
            phi_tui::BlockRole::Assistant,
            phi_tui::ImageBlock::fallback("image"),
        );
        let mut target = RenderTarget::Subagent {
            conversation: &mut child,
            session: &session,
            compact_enabled: None,
            terminal: &mut terminal,
        };
        assert!(build(&mut target).replace_history);
    }

    #[test]
    fn scrollback_limit_bounds_main_and_child_history() {
        let mut terminal = UiState::default();
        let mut child = ConversationView::default();
        let session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        for view in [&mut terminal.conversation, &mut child] {
            for index in 0..20 {
                view.push_text_block(
                    phi_tui::BlockRole::User,
                    format!("scrollback-fixture-{index}"),
                );
            }
        }
        let area = RenderArea {
            width: 80,
            height: Some(24),
        };
        let theme = Theme::default();
        let mut rows = |budget| {
            terminal.features.history_budget = budget;
            let main = build_ui_frame(
                &mut RenderTarget::Main {
                    state: &mut terminal,
                    session: &session,
                },
                area,
                &theme,
            );
            let child = build_ui_frame(
                &mut RenderTarget::Subagent {
                    terminal: &mut terminal,
                    conversation: &mut child,
                    session: &session,
                    compact_enabled: None,
                },
                area,
                &theme,
            );
            [main, child].map(|built| {
                built
                    .frame
                    .lines
                    .iter()
                    .filter(|line| line.text.contains("scrollback-fixture-"))
                    .count()
            })
        };
        let default_rows = rows(None);
        let limited_rows = rows(Some(phi_tui::HistoryBudget {
            terminal_bytes: 10_000,
            ..Default::default()
        }));
        for (default, limited) in default_rows.into_iter().zip(limited_rows) {
            assert!(limited > 0 && limited < default);
        }
    }

    #[test]
    fn resume_notice_stays_at_history_tail_after_idle_recovery() {
        let mut session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        for index in 0..100 {
            session
                .transcript
                .append_user_message(&format!("saved prompt {index}"));
        }
        let mut state = UiState::default();
        state.rebuild_history(&session);
        state
            .conversation
            .transcript_tail
            .set_history_budget(phi_tui::HistoryBudget {
                terminal_bytes: 10_000,
                ..Default::default()
            });
        state.notify(phi_tui::NotifyKind::Info, "resumed session");
        for _ in 0..3 {
            let built = history_frame(&mut state, 24);
            assert_eq!(
                built
                    .frame
                    .lines
                    .iter()
                    .filter(|line| line.text.contains("resumed session"))
                    .count(),
                1
            );
            RenderTarget::Main {
                state: &mut state,
                session: &session,
            }
            .paint(built, |_, _| Ok(()))
            .unwrap();
            assert!(state.conversation.blocks.len() < 100);
            state.recover_history(&session);
            assert!(state.conversation.blocks.last().unwrap().view_notice);
        }
        session.transcript.append_user_message("next prompt");
        state.recover_history(&session);
        let blocks = &state.conversation.blocks;
        assert!(blocks[blocks.len() - 2].view_notice);
        assert!(!blocks.last().unwrap().view_notice);
    }

    #[test]
    fn hide_thinking_blocks_in_main_and_child() {
        use crate::session::ContentBlock;

        let append_answer = |session: &mut Session, reasoning: &str, answer: &str| {
            session.append_assistant_message(
                Default::default(),
                None,
                vec![
                    ContentBlock::Thinking {
                        text: reasoning.into(),
                        metadata: None,
                    },
                    ContentBlock::Text {
                        text: answer.into(),
                        metadata: None,
                    },
                ],
                "test".into(),
                phi_sdk::providers::ProviderApi::OpenAiCompletions,
                "test".into(),
                Default::default(),
                "stop".into(),
            );
        };
        let mut session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        append_answer(&mut session, "historical reasoning", "visible answer");
        let mut committed = session.clone();
        append_answer(&mut committed, "committed reasoning", "child answer");
        let area = RenderArea::width(80);
        let theme = Theme::default();
        for hide in [false, true] {
            let mut state = crate::interactive::state::state_from_session(
                crate::interactive::assembly::InteractiveFeatures {
                    thinking_blocks: hide.into(),
                    ..Default::default()
                },
                &session,
                &Default::default(),
                Vec::new(),
                Default::default(),
                Default::default(),
            );
            assert_eq!(state.conversation.toggle_all_collapsible_blocks(), !hide);
            state.conversation.restore_live_content(Some(
                &phi_sdk::agent_instance::LiveRunSnapshot {
                    reasoning_text: "restored reasoning".into(),
                    ..Default::default()
                },
            ));
            let thinking_count = |view: &ConversationView| {
                view.blocks
                    .iter()
                    .filter(|block| matches!(block.block.body, phi_tui::BlockBody::Thinking(_)))
                    .count()
            };
            assert_eq!(
                thinking_count(&state.conversation),
                if hide { 0 } else { 2 }
            );
            let revision = state.conversation.projection_revision;
            for event in [
                phi_sdk::PhiEvent::ReasoningDelta {
                    text: "live reasoning".into(),
                },
                phi_sdk::PhiEvent::ReasoningFinished {
                    text: "live reasoning".into(),
                },
            ] {
                assert_eq!(state.conversation.project_event(event), !hide);
            }
            assert_eq!(state.conversation.projection_revision == revision, hide);
            let main = build_main_ui_frame(&mut state, &session, area, &theme).frame;
            let mut child = ConversationView::new(hide.into());
            child.blocks_expanded = Some(true);
            let snapshot = phi_sdk::agent_instance::LiveRunSnapshot {
                reasoning_text: "child reasoning".into(),
                ..Default::default()
            };
            child
                .observe_child(&session, Some(&snapshot), true)
                .unwrap();
            let revision = child.projection_revision;
            let updated = phi_sdk::agent_instance::LiveRunSnapshot {
                reasoning_text: "updated child reasoning".into(),
                ..snapshot
            };
            child.observe_child(&session, Some(&updated), true).unwrap();
            assert_eq!(child.projection_revision == revision, hide);
            let child_frame = build_ui_frame(
                &mut RenderTarget::Subagent {
                    conversation: &mut child,
                    session: &session,
                    compact_enabled: None,
                    terminal: &mut state,
                },
                area,
                &theme,
            )
            .frame;
            let contains = |frame: &phi_tui::Frame, text| {
                frame.lines.iter().any(|line| line.text.contains(text))
            };
            for frame in [&main, &child_frame] {
                assert_eq!(contains(frame, "historical reasoning"), !hide);
                assert!(contains(frame, "visible answer"));
            }
            assert_eq!(contains(&main, "live reasoning"), !hide);
            assert_eq!(contains(&child_frame, "updated child reasoning"), !hide);

            let child_source = child.source().clone();
            child.observe_child(&committed, None, false).unwrap();
            assert_eq!(child.source(), &child_source);
            let committed_frame = build_ui_frame(
                &mut RenderTarget::Subagent {
                    conversation: &mut child,
                    session: &committed,
                    compact_enabled: None,
                    terminal: &mut state,
                },
                area,
                &theme,
            )
            .frame;
            assert_eq!(contains(&committed_frame, "committed reasoning"), !hide);
            assert!(contains(&committed_frame, "child answer"));
        }
    }

    #[test]
    fn compaction_status_is_transient_and_preserves_the_draft() {
        let session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        let mut state = UiState::default();
        state.editor.set_text("draft");
        let mut idle_cursor = None;
        let mut spinner = None;
        let start = std::time::Instant::now();
        for (tick, compacting) in [false, true, true, false].into_iter().enumerate() {
            match tick {
                1 => state.conversation.start_compaction(),
                2 => {
                    let live = phi_sdk::agent_instance::LiveRunSnapshot {
                        compacting: true,
                        ..Default::default()
                    };
                    state.conversation.observe_compaction(Some(&live));
                }
                _ => {
                    state.conversation.observe_compaction(None);
                }
            }
            assert_eq!(
                state.conversation.next_clock_deadline().is_some(),
                compacting
            );
            state
                .conversation
                .advance_clocks(start + std::time::Duration::from_secs(tick as u64));
            let frame = build_main_ui_frame(
                &mut state,
                &session,
                RenderArea::width(80),
                &Theme::default(),
            )
            .frame;
            let cursor = frame.cursor.unwrap();
            assert_eq!(cursor, *idle_cursor.get_or_insert(cursor));
            assert_eq!(
                frame.lines[cursor.row - 1]
                    .text
                    .contains("Compacting... (esc to cancel)"),
                compacting
            );
            if compacting {
                let frame = frame.lines[cursor.row - 1].text.chars().nth(3);
                assert_ne!(frame, spinner);
                spinner = frame;
            }
            assert_eq!(frame.lines[cursor.row].text.trim_end(), "draft");
        }
    }

    #[test]
    fn compaction_footer_uses_new_observed_usage() {
        use phi_sdk::transcript::{AssistantExecution, ContentBlock, Usage, UsageObservation};

        let mut session =
            crate::session::new("test", "test", 200_000, &std::env::current_dir().unwrap());
        let mut transcript = session.transcript.clone();
        let mut state = UiState::default();
        let footer = |state: &mut UiState, session: &mut Session, transcript: &_| {
            super::super::sync_transcript_projection(session, &mut state.conversation, transcript);
            build_main_ui_frame(state, session, RenderArea::width(100), &Theme::default())
                .frame
                .lines
                .pop()
                .unwrap()
                .text
        };
        let append_reply = |transcript: &mut phi_sdk::transcript::Transcript, total| {
            transcript.append_assistant_message(
                AssistantExecution {
                    observed_usage: UsageObservation {
                        total_tokens: Some(total),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                None,
                vec![ContentBlock::Text {
                    metadata: None,
                    text: "reply".into(),
                }],
                "test".into(),
                phi_sdk::providers::ProviderApi::OpenAiCompletions,
                "test".into(),
                Usage {
                    input: 1_000,
                    output: 20,
                    ..Default::default()
                },
                "stop".into(),
            );
        };

        transcript.append_user_message("older input");
        transcript.append_user_message("retained input");
        let head = transcript.leaf_id.clone().unwrap();
        append_reply(&mut transcript, 160_000);
        let old_leaf = transcript.leaf_id.clone().unwrap();
        let before = footer(&mut state, &mut session, &transcript);
        assert!(before.contains("80.0%/200k"), "{before}");

        transcript.compress("summary".into(), &head).unwrap();
        let compacted_leaf = transcript.leaf_id.clone().unwrap();
        let pending = footer(&mut state, &mut session, &transcript);
        assert!(pending.contains("?/200k"), "{pending}");
        assert!(pending.contains("↑1.0k ↓20"), "{pending}");
        assert_eq!(
            session.total_estimated_tokens,
            transcript.estimated_context_tokens()
        );

        append_reply(&mut transcript, 20_000);
        let after = footer(&mut state, &mut session, &transcript);
        assert!(after.contains("10.0%/200k"), "{after}");
        assert!(after.contains("↑2.0k ↓40"), "{after}");

        for (leaf, expected) in [(old_leaf, "80.0%/200k"), (compacted_leaf, "?/200k")] {
            transcript.select_branch(Some(&leaf)).unwrap();
            assert!(footer(&mut state, &mut session, &transcript).contains(expected));
        }
    }

    #[test]
    fn main_editor_keeps_status_above_and_switch_below() {
        let mut session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        session.current_switch = "review".into();
        let mut state = UiState::default();
        state.editor.set_text("draft");
        let theme = Theme::default();
        let area = RenderArea::width(80);
        let idle = build_main_ui_frame(&mut state, &session, area, &theme).frame;
        let cursor = idle.cursor.unwrap();
        let top = cursor.row - 1;
        let bottom = cursor.row + 1;
        let suffix = format!(" {} ──", session.current_switch);
        assert_eq!(idle.lines[top].text, "─".repeat(80));
        assert!(idle.lines[bottom].text.ends_with(&suffix));
        assert_eq!(idle.lines[cursor.row].text.trim_end(), "draft");

        state.conversation.project_main_run_started();
        let active = build_main_ui_frame(&mut state, &session, area, &theme).frame;
        assert_eq!(active.cursor, Some(cursor));
        assert_eq!(active.lines.len(), idle.lines.len());
        assert!(active.lines[top].text.starts_with("── ⠋ Cooking "));
        assert_eq!(active.lines[bottom].text, idle.lines[bottom].text);
        assert_eq!(active.lines[cursor.row].text, idle.lines[cursor.row].text);
        assert_eq!(
            active
                .lines
                .iter()
                .filter(|line| line.text.contains("Cooking"))
                .count(),
            1
        );

        state
            .conversation
            .project_event(phi_sdk::PhiEvent::ProviderRecovery {
                recovery: phi_sdk::ProviderRecovery {
                    reason: phi_sdk::RecoveryReason::ProviderRetry,
                    attempt: 2,
                    max_attempts: 3,
                    delay_ms: 60_000,
                    provider: "test".into(),
                    model: "test".into(),
                },
            });
        let retry = build_main_ui_frame(&mut state, &session, area, &theme).frame;
        assert_eq!(retry.cursor, Some(cursor));
        assert!(retry.lines[top].text.contains("Retrying (2/3)"));
        assert!(retry.lines[top].text.contains("(Esc to cancel)"));
        assert_eq!(retry.lines[bottom].text, idle.lines[bottom].text);

        for width in 0..=80 {
            let frame =
                build_main_ui_frame(&mut state, &session, RenderArea::width(width), &theme).frame;
            assert!(
                frame
                    .lines
                    .iter()
                    .all(|line| { phi_tui::text::display_width(&line.text) <= usize::from(width) })
            );
            if width == 26 {
                let top = &frame.lines[frame.cursor.unwrap().row - 1].text;
                assert!(top.starts_with("── ⠋ Retry 2/3 "));
                assert!(top.contains("s · Esc ─"), "{top:?}");
            }
        }
    }

    #[test]
    fn child_frame_uses_only_conversation_and_keeps_main_editor_chrome_out() {
        let mut session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        session.transcript.append_user_message("child prompt");
        let mut conversation =
            ConversationView::child_from_session(&session, None, Default::default());
        conversation.project_main_run_started();
        let mut terminal = UiState::default();
        terminal.compact_enabled = Some(true);
        let built = build_ui_frame(
            &mut RenderTarget::Subagent {
                conversation: &mut conversation,
                session: &session,
                compact_enabled: None,
                terminal: &mut terminal,
            },
            RenderArea {
                width: 80,
                height: Some(24),
            },
            &Theme::default(),
        );
        assert!(built.frame.cursor.is_none());
        assert!(
            !built
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains(" (auto)"))
        );
        assert!(
            built
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("child prompt"))
        );
        assert!(
            built
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("Cooking"))
        );
        assert!(
            built
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("test"))
        );
    }

    #[test]
    fn editor_input_preserves_history_before_and_after_budget_eviction() {
        const OVERFLOW_BLOCKS: usize = 512;
        const OUTPUT_ROWS: usize = 40;
        let output = (0..OUTPUT_ROWS)
            .map(|row| format!("history row {row}: retained terminal content"))
            .collect::<Vec<_>>()
            .join("\n");
        let session = crate::session::new("test", "test", 0, &std::env::current_dir().unwrap());
        for budget in [
            phi_tui::HistoryBudget::default(),
            phi_tui::HistoryBudget {
                terminal_bytes: 400_000,
                ..phi_tui::HistoryBudget::default()
            },
        ] {
            let mut state = UiState::default();
            state
                .conversation
                .transcript_tail
                .set_history_budget(budget);
            let mut appended_blocks = 0;
            for block_count in [1, OVERFLOW_BLOCKS] {
                state.editor.clear();
                for _ in 0..block_count {
                    state.conversation.push_agent_result_block(
                        "tool",
                        &output,
                        phi_tui::BlockStatus::Success,
                    );
                    appended_blocks += 1;
                    let built = history_frame(&mut state, 24);
                    RenderTarget::Main {
                        state: &mut state,
                        session: &session,
                    }
                    .paint(built, |_, _| Ok(()))
                    .unwrap();
                }
                if block_count == OVERFLOW_BLOCKS {
                    assert!(state.conversation.blocks.len() < appended_blocks);
                } else {
                    assert_eq!(state.conversation.blocks.len(), appended_blocks);
                }
                let baseline = history_frame(&mut state, 24);
                assert!(!baseline.replace_history);
                let retained_blocks = state.conversation.blocks.len();
                let projection_revision = state.conversation.projection_revision;
                let initial_rows = baseline.frame.lines.len();
                let mut longest_frame = initial_rows;
                for input_length in [1, 20, 76, 77, 78, 79, 80, 81, 160, 320, 1, 0] {
                    let draft = "x".repeat(input_length);
                    state.editor.set_text(&draft);
                    let built = history_frame(&mut state, 24);
                    assert!(!built.replace_history, "draft length {input_length}");
                    assert_eq!(built.receipt.revision, baseline.receipt.revision);
                    assert_eq!(built.receipt.first, baseline.receipt.first);
                    assert_eq!(built.receipt.retire, baseline.receipt.retire);
                    assert_eq!(state.conversation.projection_revision, projection_revision);
                    assert_eq!(state.editor.text(), draft);
                    longest_frame = longest_frame.max(built.frame.lines.len());
                    RenderTarget::Main {
                        state: &mut state,
                        session: &session,
                    }
                    .paint(built, |_, _| Ok(()))
                    .unwrap();
                    assert_eq!(state.conversation.blocks.len(), retained_blocks);
                }
                assert!(longest_frame > initial_rows, "editor did not wrap");
            }
        }
    }

    #[test]
    fn history_window_survives_resize_and_repeated_expansion() {
        let mut state = UiState::default();
        state
            .conversation
            .transcript_tail
            .set_history_budget(phi_tui::HistoryBudget {
                terminal_bytes: 400_000,
                ..phi_tui::HistoryBudget::default()
            });
        let output = (0..10)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        for _ in 0..250 {
            state.conversation.push_agent_result_block(
                "tool",
                &output,
                phi_tui::BlockStatus::Success,
            );
        }
        let initial = history_frame(&mut state, 24);
        let first = initial.receipt.retire.expect("retained history");
        state.conversation.retire_transcript_before(first);
        state.conversation.buffer_first_block = Some(first);
        assert!(state.conversation.blocks.len() < 250);
        let resized = history_frame(&mut state, 60);
        assert_eq!(resized.receipt.retire, Some(first));
        assert_eq!(resized.receipt.revision, initial.receipt.revision);
        for _ in 0..4 {
            assert!(state.conversation.toggle_all_collapsible_blocks());
            let built = history_frame(&mut state, 24);
            assert_eq!(built.receipt.retire, Some(first));
            assert!(built.replace_history);
            RenderTarget::Main {
                state: &mut state,
                session: &crate::session::new("test", "test", 0, &std::env::current_dir().unwrap()),
            }
            .paint(built, |_, _| Ok(()))
            .unwrap();
            assert!(!history_frame(&mut state, 24).replace_history);
        }
        assert_eq!(
            history_frame(&mut state, 24).frame.lines,
            initial.frame.lines
        );
    }

    #[test]
    fn foreground_agent_status_shares_tool_heading() {
        use crate::interactive::state::SubagentStatus;
        use phi_tui::ThemeColor;

        let mut state = UiState::default();
        let tool = state
            .conversation
            .project_tool_call_started("agent-call", "Agent", "{}", None);
        assert_eq!(
            state
                .conversation
                .subagent_status_target(Some("agent-call"), "probe"),
            Some(tool)
        );
        for (status, label, marker, color) in [
            (
                SubagentStatus::Running,
                "running",
                "[-]",
                ThemeColor::Warning,
            ),
            (
                SubagentStatus::Success,
                "complete",
                "[x]",
                ThemeColor::Success,
            ),
            (SubagentStatus::Failed, "failed", "[!]", ThemeColor::Error),
            (
                SubagentStatus::Cancelled,
                "cancelled",
                "[ ]",
                ThemeColor::Dim,
            ),
            (
                SubagentStatus::Interrupted,
                "interrupted",
                "[!]",
                ThemeColor::Error,
            ),
        ] {
            state
                .conversation
                .project_subagent_status(tool, "probe", status);
            let built = history_frame(&mut state, 24);
            let heading = format!("⏺  Agent [{{}}] · {marker} probe · {label}");
            let line = built
                .frame
                .lines
                .iter()
                .find(|line| line.text.trim_end() == heading)
                .unwrap();
            assert!(
                line.segments
                    .iter()
                    .any(|segment| segment.text() == marker && segment.color() == color)
            );
            assert!(
                line.segments
                    .iter()
                    .any(|segment| segment.text() == format!(" probe · {label}")
                        && segment.color() == ThemeColor::Dim)
            );
        }
    }

    #[test]
    fn user_prompt_folds_above_one_third_of_terminal_height() {
        let mut state = UiState::default();
        let prompt = (0..9)
            .map(|line| format!("prompt line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        state
            .conversation
            .push_text_block(phi_tui::BlockRole::User, prompt.as_str());

        let collapsed = history_frame(&mut state, 24);
        let lines: Vec<_> = collapsed
            .frame
            .lines
            .iter()
            .map(|line| line.text.trim_end())
            .collect();
        assert!(
            lines.iter().any(|line| line.contains("└╴ +4 lines")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|line| line.contains("prompt line 4")));
        assert!(!lines.iter().any(|line| line.contains("prompt line 5")));

        let expanded = history_frame(&mut state, 30);
        assert!(
            expanded
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("prompt line 8"))
        );

        state.conversation.blocks_expanded = Some(true);
        let overridden = history_frame(&mut state, 24);
        assert!(
            overridden
                .frame
                .lines
                .iter()
                .any(|line| line.text.contains("prompt line 8"))
        );
    }
}

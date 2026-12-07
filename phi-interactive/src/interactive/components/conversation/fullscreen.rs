//! Bounded browsing of the selected conversation's display projection.

use std::collections::HashMap;

use phi_tui::{
    BlockRole, Frame, HistoryBudget, KeyInput, RenderArea, RuntimeEvent, StyledLine,
    TranscriptRenderRequest, TranscriptTail, TranscriptViewport, TuiRuntime,
};

use super::{BlockId, ConversationSource, ConversationView};
use crate::interactive::components::input::UiAction;

const WHEEL_ROWS: usize = 3;

#[derive(Debug, PartialEq, Eq)]
pub(in crate::interactive) enum BlockClick {
    Ignored,
    Folded,
    OpenFile(String),
}

#[derive(Default)]
struct ViewState {
    viewport: TranscriptViewport,
    folds: HashMap<BlockId, bool>,
}

#[derive(Default)]
pub(in crate::interactive) struct FullscreenView {
    chat: ViewState,
    transcript: Option<ViewState>,
    source: Option<ConversationSource>,
    layout: TranscriptTail,
    chrome: Option<(RenderArea, Frame)>,
    viewport_revision: Option<u64>,
    prompt_rows: Vec<usize>,
    fold_revision: u64,
}

impl FullscreenView {
    pub(in crate::interactive) fn is_transcript(&self) -> bool {
        self.transcript.is_some()
    }

    pub(in crate::interactive) fn toggle_transcript(&mut self) {
        if self.is_transcript() {
            self.close_transcript();
        } else {
            self.chat.viewport.clear_selection();
            self.transcript = Some(ViewState::default());
            self.fold_revision = self.fold_revision.wrapping_add(1);
        }
    }

    pub(in crate::interactive) fn close_transcript(&mut self) {
        if self.transcript.take().is_some() {
            self.fold_revision = self.fold_revision.wrapping_add(1);
        }
    }

    pub(in crate::interactive) fn request_viewport_render(
        &mut self,
        runtime: &mut TuiRuntime<UiAction>,
    ) {
        let viewport_only = !runtime.render_requested();
        runtime.request_interactive_render();
        self.viewport_revision = viewport_only.then(|| runtime.render_revision());
    }

    pub(in crate::interactive) fn chat_chrome(
        &mut self,
        source: &ConversationSource,
        area: RenderArea,
        revision: u64,
        build: impl FnOnce() -> Frame,
    ) -> Frame {
        // Any subsequent render request (content, focus, resize, etc.) wins.
        let viewport_only = self.viewport_revision.take() == Some(revision);
        if viewport_only
            && self.source.as_ref() == Some(source)
            && let Some((cached_area, frame)) = &self.chrome
            && *cached_area == area
        {
            return frame.clone();
        }
        let frame = build();
        self.chrome = Some((area, frame.clone()));
        frame
    }

    /// Render at most `height` transcript rows. The caller owns all surrounding chrome.
    pub(in crate::interactive) fn visible_lines(
        &mut self,
        conversation: &ConversationView,
        mut request: TranscriptRenderRequest,
        height: usize,
        budget: Option<HistoryBudget>,
    ) -> Vec<StyledLine> {
        let source_changed = self.source.as_ref() != Some(conversation.source());
        if source_changed {
            *self = Self {
                transcript: self.is_transcript().then(ViewState::default),
                source: Some(conversation.source().clone()),
                layout: conversation.transcript_tail.fork_viewport(),
                chrome: self.chrome.take(),
                ..Self::default()
            };
        }
        if let Some(budget) = budget {
            self.layout.set_history_budget(budget);
        }
        request.expansion_key_hint = Some("click");
        request.projection_revision = request.projection_revision.wrapping_add(self.fold_revision);
        let view = self.transcript.as_ref().unwrap_or(&self.chat);
        let expansion = |id| view.folds.get(&id).copied();
        if conversation.layout_with_expansion(&mut self.layout, request, expansion)
            || source_changed
        {
            for view in std::iter::once(&mut self.chat).chain(self.transcript.iter_mut()) {
                view.viewport.clear_selection();
                view.folds
                    .retain(|id, _| conversation.block_positions.contains_key(id));
            }
            self.prompt_rows.clear();
            let mut last_prompt_group = None;
            for (id, rows, ..) in self.layout.retained_blocks() {
                if let Some(&index) = conversation.block_positions.get(&id) {
                    let block = &conversation.blocks[index];
                    if block.role == BlockRole::User && last_prompt_group != Some(block.group_id) {
                        self.prompt_rows.push(rows.start);
                        last_prompt_group = Some(block.group_id);
                    }
                }
            }
        }
        self.transcript
            .as_mut()
            .unwrap_or(&mut self.chat)
            .viewport
            .visible_lines(&self.layout, height)
    }

    /// Return expanded display rows, without changing the primary layout or disclosure.
    pub(in crate::interactive) fn expanded_transcript(
        &self,
        conversation: &ConversationView,
        mut request: TranscriptRenderRequest,
        budget: Option<HistoryBudget>,
    ) -> Vec<StyledLine> {
        // Keep the active display's retention cutoff, without advancing it or changing
        // disclosure. Before the first frame for this source, use the primary cutoff.
        let retained = if self.source.as_ref() == Some(conversation.source()) {
            &self.layout
        } else {
            &conversation.transcript_tail
        };
        let mut layout = retained.fork_viewport();
        if let Some(budget) = budget {
            layout.set_history_budget(budget);
        }
        // Bypass the cached primary request: expansion is deliberately different here.
        request.projection_revision = !conversation.projection_revision;
        request.expansion_key_hint = None;
        request.text_expansion_row_limit = None;
        conversation.layout_with_expansion(&mut layout, request, |_| Some(true));
        layout.retained_lines(0, usize::MAX)
    }

    /// Consume navigation keys for the current mode, including at scroll boundaries.
    pub(in crate::interactive) fn input(
        &mut self,
        event: &RuntimeEvent,
        source: &ConversationSource,
    ) -> bool {
        if self.source.as_ref() != Some(source) {
            return false;
        }
        let RuntimeEvent::Key(key) = event else {
            return false;
        };
        let transcript = self.is_transcript();
        let viewport = &mut self.transcript.as_mut().unwrap_or(&mut self.chat).viewport;
        let top = viewport.top(&self.layout);
        let row = match (transcript, key) {
            (_, KeyInput::MouseScrollUp) => top.saturating_sub(WHEEL_ROWS),
            (_, KeyInput::MouseScrollDown) => top.saturating_add(WHEEL_ROWS),
            (false, KeyInput::PageUp) => top.saturating_sub(viewport.height().max(1)),
            (false, KeyInput::PageDown) => top.saturating_add(viewport.height().max(1)),
            (true, KeyInput::Char('k')) => top.saturating_sub(1),
            (true, KeyInput::Char('j')) => top.saturating_add(1),
            (true, KeyInput::Char('g')) => {
                viewport.scroll_to_start();
                return true;
            }
            (true, KeyInput::Char('G')) => {
                viewport.follow_tail();
                return true;
            }
            (true, KeyInput::Char(brace @ ('{' | '}'))) => {
                let previous = *brace == '{';
                viewport.jump_to_row(&self.layout, |origin| {
                    let index = if previous {
                        self.prompt_rows
                            .partition_point(|&row| row < origin)
                            .checked_sub(1)?
                    } else {
                        self.prompt_rows.partition_point(|&row| row <= origin)
                    };
                    self.prompt_rows.get(index).copied()
                });
                return true;
            }
            _ => return false,
        };
        viewport.scroll_to(&self.layout, row);
        true
    }

    pub(in crate::interactive) fn mouse(
        &mut self,
        event: Option<&RuntimeEvent>,
    ) -> (Option<(u16, u16)>, bool) {
        self.transcript
            .as_mut()
            .unwrap_or(&mut self.chat)
            .viewport
            .mouse(&self.layout, event)
    }

    pub(in crate::interactive) fn click_block(
        &mut self,
        row: u16,
        column: u16,
        conversation: &ConversationView,
    ) -> BlockClick {
        if self.source.as_ref() != Some(conversation.source()) {
            return BlockClick::Ignored;
        }
        let view = self.transcript.as_mut().unwrap_or(&mut self.chat);
        let Some(hit) = view.viewport.hit_block(&self.layout, row, column) else {
            return BlockClick::Ignored;
        };
        if let Some(uri) = hit.input_link {
            return BlockClick::OpenFile(uri.to_owned());
        }
        let Some(expanded) = hit.expanded else {
            return BlockClick::Ignored;
        };
        view.viewport.pin_top(&self.layout);
        view.folds.insert(hit.block_id, !expanded);
        self.fold_revision = self.fold_revision.wrapping_add(1);
        BlockClick::Folded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(conversation: &ConversationView) -> TranscriptRenderRequest {
        TranscriptRenderRequest {
            width: 88,
            row_budget: 2,
            projection_revision: conversation.projection_revision,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        }
    }

    fn frame(
        view: &mut FullscreenView,
        conversation: &ConversationView,
        height: usize,
    ) -> Vec<StyledLine> {
        view.visible_lines(conversation, request(conversation), height, None)
    }

    fn key(view: &mut FullscreenView, conversation: &ConversationView, key: KeyInput) -> bool {
        match key {
            KeyInput::MouseDown { row, column } => {
                assert!(view.mouse(Some(&RuntimeEvent::Key(key))).0.is_none());
                let release = RuntimeEvent::Key(KeyInput::MouseUp { row, column });
                view.mouse(Some(&release)).0.is_some_and(|(row, column)| {
                    view.click_block(row, column, conversation) == BlockClick::Folded
                })
            }
            _ => view.input(&RuntimeEvent::Key(key), conversation.source()),
        }
    }

    fn conversation_with_output() -> ConversationView {
        let mut conversation = ConversationView::default();
        for row in 0..10 {
            conversation.push_text_block(BlockRole::Assistant, format!("message-{row:02}"));
        }
        conversation
    }

    #[test]
    fn chat_chrome_reuses_only_an_isolated_viewport_request() {
        let conversation = conversation_with_output();
        let other = conversation_with_output();
        let mut view = FullscreenView::default();
        frame(&mut view, &conversation, 3);
        let area = RenderArea::width(88);
        let build = |text| Frame {
            lines: vec![StyledLine::new(text, phi_tui::ThemeColor::Default)],
            ..Frame::default()
        };
        view.chat_chrome(conversation.source(), area, 0, || build("old"));
        let mut runtime = TuiRuntime::new();
        view.request_viewport_render(&mut runtime);
        let cached = view.chat_chrome(
            conversation.source(),
            area,
            runtime.render_revision(),
            || panic!("viewport-only repaint rebuilt chrome"),
        );
        assert_eq!(cached.lines[0].text, "old");

        for earlier in ["pending", "superseded"] {
            let mut runtime = TuiRuntime::new();
            if earlier == "pending" {
                runtime.request_render();
            }
            view.request_viewport_render(&mut runtime);
            if earlier == "superseded" {
                runtime.request_render();
            }
            let updated = view.chat_chrome(
                conversation.source(),
                area,
                runtime.render_revision(),
                || build(earlier),
            );
            assert_eq!(updated.lines[0].text, earlier);
        }

        for (source, new_area) in [
            (conversation.source(), RenderArea::width(60)),
            (other.source(), area),
        ] {
            view.chat_chrome(conversation.source(), area, 0, || build("old"));
            let mut runtime = TuiRuntime::new();
            view.request_viewport_render(&mut runtime);
            let updated = view.chat_chrome(source, new_area, runtime.render_revision(), || {
                build("updated")
            });
            assert_eq!(updated.lines[0].text, "updated");
        }
    }

    #[test]
    fn chat_keeps_its_pinned_row_across_updates_resize_and_transcript() {
        let mut conversation = conversation_with_output();
        let mut view = FullscreenView::default();
        assert!(!view.is_transcript());
        assert!(
            frame(&mut view, &conversation, 3)[2]
                .text
                .contains("message-09")
        );
        assert!(!key(&mut view, &conversation, KeyInput::Char('k')));
        assert!(key(&mut view, &conversation, KeyInput::PageUp));
        assert!(key(&mut view, &conversation, KeyInput::MouseScrollUp));
        let pinned = frame(&mut view, &conversation, 3);
        assert!(pinned[0].text.contains("message-05"));

        conversation.push_text_block(BlockRole::Assistant, "new output");
        assert_eq!(frame(&mut view, &conversation, 3), pinned);
        let tall = frame(&mut view, &conversation, 40);
        assert!(tall[0].text.contains("message-00"));
        assert!(key(&mut view, &conversation, KeyInput::PageDown));
        assert_eq!(frame(&mut view, &conversation, 3), pinned);

        view.toggle_transcript();
        assert!(view.is_transcript());
        assert!(
            frame(&mut view, &conversation, 2)[1]
                .text
                .contains("new output")
        );
        assert!(key(&mut view, &conversation, KeyInput::Char('g')));
        view.toggle_transcript();
        assert_eq!(frame(&mut view, &conversation, 3), pinned);

        view.toggle_transcript();
        assert!(
            frame(&mut view, &conversation, 2)[1]
                .text
                .contains("new output")
        );
        view.close_transcript();
        assert!(!view.is_transcript());
        assert_eq!(frame(&mut view, &conversation, 3), pinned);
    }

    #[test]
    fn transcript_vi_keys_move_by_row_and_prompt_group() {
        let mut conversation = ConversationView::default();
        let first = conversation.push_text_block(BlockRole::User, "first prompt");
        let continuation = conversation.push_text_block(BlockRole::User, "prompt continuation");
        conversation.set_block_group(continuation, first);
        conversation.push_text_block(BlockRole::Assistant, "first reply");
        conversation.push_text_block(BlockRole::User, "second prompt");
        conversation.push_text_block(BlockRole::Assistant, "second reply");
        let mut view = FullscreenView::default();
        view.toggle_transcript();
        assert!(
            frame(&mut view, &conversation, 1)[0]
                .text
                .contains("second reply")
        );
        for ignored in [KeyInput::PageUp, KeyInput::Ctrl('o')] {
            assert!(!key(&mut view, &conversation, ignored));
        }
        assert!(key(&mut view, &conversation, KeyInput::MouseScrollUp));
        assert!(frame(&mut view, &conversation, 1)[0].text.trim().is_empty());
        assert!(key(&mut view, &conversation, KeyInput::MouseScrollDown));
        assert!(
            frame(&mut view, &conversation, 1)[0]
                .text
                .contains("second reply")
        );
        assert!(key(&mut view, &conversation, KeyInput::Char('g')));
        assert!(
            frame(&mut view, &conversation, 1)[0]
                .text
                .contains("first prompt")
        );
        assert!(key(&mut view, &conversation, KeyInput::Char('k')));
        assert!(key(&mut view, &conversation, KeyInput::Char('j')));
        assert!(frame(&mut view, &conversation, 1)[0].text.trim().is_empty());
        assert!(key(&mut view, &conversation, KeyInput::Char('}')));
        assert!(
            frame(&mut view, &conversation, 1)[0]
                .text
                .contains("second prompt")
        );
        assert!(key(&mut view, &conversation, KeyInput::Char('{')));
        assert!(
            frame(&mut view, &conversation, 1)[0]
                .text
                .contains("first prompt")
        );
        assert!(key(&mut view, &conversation, KeyInput::Char('G')));
        conversation.push_text_block(BlockRole::Assistant, "streamed tail");
        assert!(
            frame(&mut view, &conversation, 1)[0]
                .text
                .contains("streamed tail")
        );
    }

    #[test]
    fn prompt_jumps_work_when_all_prompts_fit_on_the_last_screen() {
        let mut conversation = ConversationView::default();
        for prompt in ["first prompt", "second prompt", "third prompt"] {
            conversation.push_text_block(BlockRole::User, prompt);
            conversation.push_text_block(BlockRole::Assistant, "reply");
        }
        let mut view = FullscreenView::default();
        view.toggle_transcript();
        let tail = frame(&mut view, &conversation, 24);
        assert!(tail[0].text.contains("first prompt"));

        for (input, row, prompt) in [
            ('{', 0, "third prompt"),
            ('{', 0, "second prompt"),
            ('{', 0, "first prompt"),
            ('}', 0, "second prompt"),
            ('}', 0, "third prompt"),
            ('k', 1, "third prompt"),
            ('j', 0, "third prompt"),
            ('k', 1, "third prompt"),
            ('}', 0, "third prompt"),
        ] {
            assert!(key(&mut view, &conversation, KeyInput::Char(input)));
            let rows = frame(&mut view, &conversation, 24);
            assert!(
                rows[row].text.contains(prompt),
                "{input}: row {row} should contain {prompt}"
            );
        }

        assert!(key(&mut view, &conversation, KeyInput::Char('G')));
        assert_eq!(frame(&mut view, &conversation, 24), tail);
    }

    #[test]
    fn source_switch_does_not_apply_old_navigation_or_anchors() {
        let conversation = conversation_with_output();
        let mut other = ConversationView::default();
        other.push_text_block(BlockRole::Assistant, "other first");
        other.push_text_block(BlockRole::Assistant, "other tail");
        let mut view = FullscreenView::default();
        view.toggle_transcript();
        frame(&mut view, &conversation, 1);
        assert!(key(&mut view, &conversation, KeyInput::Char('g')));
        assert!(!key(&mut view, &other, KeyInput::Char('g')));
        assert!(frame(&mut view, &other, 0).is_empty());
        assert!(view.is_transcript());
        assert!(frame(&mut view, &other, 1)[0].text.contains("other tail"));
    }

    #[test]
    fn click_disclosure_is_local_to_each_view() {
        let mut conversation = ConversationView::default();
        conversation.push_text_block(BlockRole::Assistant, "fixed output");
        let prompt = conversation.push_text_block(
            BlockRole::User,
            "prompt header\nline two\nline three\nline four\nline five\nexpanded marker",
        );
        let mut view = FullscreenView::default();
        let original = frame(&mut view, &conversation, 12);
        assert!(
            original
                .iter()
                .any(|row| row.text.contains("expanded marker"))
        );
        for row in [0, 1, 10, 12] {
            assert!(!key(
                &mut view,
                &conversation,
                KeyInput::MouseDown { row, column: 0 }
            ));
        }
        let click = KeyInput::MouseDown { row: 2, column: 0 };
        assert!(key(&mut view, &conversation, click.clone()));
        let collapsed = frame(&mut view, &conversation, 12);
        assert!(
            !collapsed
                .iter()
                .any(|row| row.text.contains("expanded marker"))
        );
        assert!(conversation.block_is_expanded(prompt));

        view.toggle_transcript();
        assert_eq!(frame(&mut view, &conversation, 12), original);
        assert!(key(&mut view, &conversation, click));
        assert_eq!(frame(&mut view, &conversation, 12), collapsed);
        let export = view.expanded_transcript(&conversation, request(&conversation), None);
        assert!(
            export
                .iter()
                .any(|row| row.text.contains("expanded marker"))
        );
        assert_eq!(frame(&mut view, &conversation, 12), collapsed);
        view.close_transcript();
        assert_eq!(frame(&mut view, &conversation, 12), collapsed);
        view.toggle_transcript();
        assert_eq!(frame(&mut view, &conversation, 12), original);
    }

    #[test]
    fn reverse_drag_highlights_multiple_rows_until_next_press() {
        let mut conversation = ConversationView::default();
        let id = conversation.project_tool_block(
            "Write",
            serde_json::json!({ "path": "中文.txt", "content": "output marker" }).to_string(),
        );
        conversation.project_tool_result(id, "Written 13 bytes", false, None);
        let mut view = FullscreenView::default();
        let original = frame(&mut view, &conversation, 12);
        let cell = |target| {
            original
                .iter()
                .enumerate()
                .find_map(|(row, line)| {
                    line.text.find(target).map(|offset| {
                        (
                            row as u16,
                            phi_tui::text::display_width(&line.text[..offset]) as u16,
                        )
                    })
                })
                .unwrap()
        };
        let (title, path) = cell("中文.txt");
        let (output, marker) = cell("output marker");
        let press = RuntimeEvent::Key(KeyInput::MouseDown {
            row: output,
            column: marker + 2,
        });
        let drag = RuntimeEvent::Key(KeyInput::MouseDrag {
            row: title,
            column: path + 1,
        });
        let release = RuntimeEvent::Key(KeyInput::MouseUp {
            row: title,
            column: path + 1,
        });
        assert_eq!(view.mouse(Some(&press)), (None, false));
        assert_eq!(view.mouse(Some(&drag)), (None, true));
        let highlighted = frame(&mut view, &conversation, 12);
        assert_ne!(
            highlighted[usize::from(title)],
            original[usize::from(title)]
        );
        assert!(
            highlighted[usize::from(output)]
                .segments
                .iter()
                .any(|segment| segment.text().ends_with("out"))
        );
        assert_eq!(view.mouse(Some(&release)), (None, false));
        assert_eq!(frame(&mut view, &conversation, 12), highlighted);
        assert_eq!(view.mouse(Some(&press)), (None, true));
        assert_eq!(frame(&mut view, &conversation, 12), original);
    }

    #[test]
    fn tool_click_accepts_wrapped_title_and_output() {
        let mut conversation = ConversationView::default();
        let tool = conversation.project_tool_block(
            "Bash",
            serde_json::json!({ "command": format!("{}\ntitle-continuation]", "echo 中文; ".repeat(15)) }).to_string(),
        );
        conversation.project_tool_result(tool, "output-marker\nsecond output row", false, None);
        let mut view = FullscreenView::default();
        for _ in 0..2 {
            let before = frame(&mut view, &conversation, 20);
            let row = |marker| {
                before
                    .iter()
                    .position(|line| line.text.contains(marker))
                    .unwrap() as u16
            };
            assert_eq!(
                view.click_block(row("output-marker"), 5, &conversation),
                BlockClick::Folded
            );
            let after = frame(&mut view, &conversation, 20);
            let title = after
                .iter()
                .position(|line| line.text.contains("title-continuation"))
                .unwrap() as u16;
            for column in [0, 87] {
                assert_eq!(
                    view.click_block(title, column, &conversation),
                    BlockClick::Ignored
                );
            }
            assert_eq!(
                view.click_block(title, 5, &conversation),
                BlockClick::Folded
            );
            view.toggle_transcript();
        }
    }

    #[test]
    fn only_tool_title_paths_open_links() {
        let read_path = "中文 files/renderer.rs:9-10";
        let cases: [(_, _, &[_], &[_]); 5] = [
            (
                "Write",
                "new file.txt",
                &["new file.txt"],
                &["Write", "result for"],
            ),
            (
                "Edit",
                "existing.txt",
                &["existing.txt"],
                &["Edit", "result for"],
            ),
            (
                "Read",
                read_path,
                &["中文", " files", ":9-10"],
                &["Read", ":209-239"],
            ),
            ("Grep", "中文", &["中文"], &["中文"]),
            ("Glob", "中文", &["中文"], &["中文"]),
        ];
        let working_dir = std::env::current_dir().unwrap().join("tool workspace");
        for (name, path, link_labels, fold_labels) in cases {
            let mut conversation = ConversationView {
                working_dir: working_dir.clone(),
                ..ConversationView::default()
            };
            let output = format!("result for {path}");
            let args = match name {
                "Write" => serde_json::json!({"path": path, "content": &output}).to_string(),
                "Read" => serde_json::json!({"path": path, "offset": 209, "limit": 31}).to_string(),
                "Grep" | "Glob" => {
                    // Keep the duplicate pattern text before the link label.
                    let label = serde_json::Value::from(path);
                    format!(r#"{{"pattern":{label},"path":{label}}}"#)
                }
                _ => serde_json::json!({"path": path}).to_string(),
            };
            let id = conversation.project_tool_block(name, args);
            let result = if name == "Write" { "Written" } else { &output };
            conversation.project_tool_result(id, result, false, None);
            let expected = BlockClick::OpenFile(
                url::Url::from_file_path(working_dir.join(path))
                    .unwrap()
                    .to_string(),
            );
            let mut view = FullscreenView::default();
            for _ in 0..2 {
                let before = frame(&mut view, &conversation, 20);
                let row = before
                    .iter()
                    .position(|line| line.text.contains(name))
                    .unwrap();
                let title = &before[row].text;
                for &label in link_labels {
                    let offset = title.rfind(label).unwrap();
                    let column = phi_tui::text::display_width(&title[..offset]) as u16;
                    assert_eq!(
                        view.click_block(row as u16, column, &conversation),
                        expected,
                        "{name}: {label}"
                    );
                }
                assert_eq!(frame(&mut view, &conversation, 20), before);
                for &label in fold_labels {
                    let lines = frame(&mut view, &conversation, 20);
                    let (row, line, offset) = lines
                        .iter()
                        .enumerate()
                        .find_map(|(row, line)| {
                            line.text.find(label).map(|offset| (row, line, offset))
                        })
                        .unwrap();
                    let column = phi_tui::text::display_width(&line.text[..offset]) as u16;
                    assert_eq!(
                        view.click_block(row as u16, column, &conversation),
                        BlockClick::Folded,
                        "{name}: {label}"
                    );
                }
                view.toggle_transcript();
            }
        }
    }

    #[test]
    fn click_pins_tail_viewport_across_expansion_and_new_output() {
        let mut conversation = conversation_with_output();
        let prompt = conversation.push_text_block(
            BlockRole::User,
            "prompt header\nline two\nline three\nline four\nline five\nline six\nexpanded marker",
        );
        assert!(conversation.toggle_all_collapsible_blocks());
        let mut view = FullscreenView::default();
        // Leave a row above the five-row preview and its footer to verify pinning.
        let height = 7;
        let before = frame(&mut view, &conversation, height);
        let row = before
            .iter()
            .position(|row| row.text.contains("prompt header"))
            .unwrap();
        assert!(row > 0);
        assert!(key(
            &mut view,
            &conversation,
            KeyInput::MouseDown {
                row: row as u16,
                column: 0
            }
        ));
        let after = frame(&mut view, &conversation, height);
        assert_eq!(before[0], after[0]);
        assert_ne!(before, after);
        assert!(!conversation.block_is_expanded(prompt));
        conversation.push_text_block(BlockRole::Assistant, "new output");
        assert_eq!(frame(&mut view, &conversation, height), after);
    }

    #[test]
    fn export_expands_locally_without_reopening_evicted_history() {
        let mut conversation = ConversationView::default();
        conversation.push_text_block(BlockRole::Assistant, "outside retention");
        let prompt = conversation.push_text_block(
            BlockRole::User,
            "prompt header\nline two\nline three\nline four\nline five\nexpanded marker",
        );
        assert!(conversation.toggle_all_collapsible_blocks());
        assert!(!conversation.block_is_expanded(prompt));
        let request = request(&conversation);
        // Keep the evicted block in the projection, but seed the layout's cutoff at the prompt.
        let block = &conversation.blocks[1];
        let primary = conversation.transcript_tail.materialize(
            std::iter::once(block.block.view(prompt, BlockRole::User, true)),
            request,
        );
        let mut view = FullscreenView::default();
        let before = frame(&mut view, &conversation, 12);
        assert!(
            !before
                .iter()
                .any(|row| row.text.contains("expanded marker"))
        );
        let exported = view.expanded_transcript(&conversation, request, None);
        assert!(
            exported
                .iter()
                .any(|row| row.text.contains("expanded marker"))
        );
        assert!(
            !exported
                .iter()
                .any(|row| row.text.contains("outside retention"))
        );
        assert!(!conversation.block_is_expanded(prompt));
        assert_eq!(frame(&mut view, &conversation, 12), before);
        let after = conversation.materialize(request);
        assert_eq!(after.first_block, primary.first_block);
        assert_eq!(after.history_revision, primary.history_revision);
        assert_eq!(after.lines, primary.lines);
    }
}

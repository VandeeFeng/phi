//! Bounded browsing of the selected conversation's display projection.

use std::{collections::HashMap, ops::Range};

use phi_tui::{
    BlockRole, HistoryBudget, KeyInput, RuntimeEvent, StyledLine, TranscriptRenderRequest,
    TranscriptTail,
};

use super::components::conversation::{BlockId, ConversationSource, ConversationView};

const WHEEL_ROWS: usize = 3;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BlockClick {
    Ignored,
    Folded,
    OpenFile(String),
}

struct BlockRows {
    id: BlockId,
    rows: Range<usize>,
    expanded: Option<bool>,
}

#[derive(Clone, Copy)]
enum AnchorRow {
    WithinBlock(usize),
    AfterBlock,
}

#[derive(Clone, Copy, Default)]
enum ScrollPosition {
    #[default]
    FollowTail,
    Start,
    Pinned(BlockId, AnchorRow),
}

enum ScrollMotion {
    Up(usize),
    Down(usize),
    Start,
    End,
    PreviousPrompt,
    NextPrompt,
}

#[derive(Default)]
pub(super) struct FullscreenView {
    transcript_open: bool,
    chat_position: ScrollPosition,
    transcript_position: ScrollPosition,
    source: Option<ConversationSource>,
    layout: TranscriptTail,
    blocks: Vec<BlockRows>,
    prompt_rows: Vec<usize>,
    chat_folds: HashMap<BlockId, bool>,
    transcript_folds: HashMap<BlockId, bool>,
    fold_revision: u64,
    viewport_height: usize,
}

impl FullscreenView {
    pub(super) fn is_transcript(&self) -> bool {
        self.transcript_open
    }

    pub(super) fn toggle_transcript(&mut self) {
        if self.transcript_open {
            self.close_transcript();
        } else {
            self.transcript_open = true;
            self.transcript_position = ScrollPosition::FollowTail;
            self.fold_revision = self.fold_revision.wrapping_add(1);
        }
    }

    pub(super) fn close_transcript(&mut self) {
        if self.transcript_open {
            self.transcript_open = false;
            self.transcript_folds.clear();
            self.fold_revision = self.fold_revision.wrapping_add(1);
        }
    }

    /// Render at most `height` transcript rows. The caller owns all surrounding chrome.
    pub(super) fn visible_lines(
        &mut self,
        conversation: &ConversationView,
        mut request: TranscriptRenderRequest,
        height: usize,
        budget: Option<HistoryBudget>,
    ) -> Vec<StyledLine> {
        let source_changed = self.source.as_ref() != Some(conversation.source());
        if source_changed {
            *self = Self {
                transcript_open: self.transcript_open,
                source: Some(conversation.source().clone()),
                layout: conversation.transcript_tail.fork_viewport(),
                ..Self::default()
            };
        }
        if let Some(budget) = budget {
            self.layout.set_history_budget(budget);
        }
        request.expansion_key_hint = Some("click");
        request.projection_revision = request.projection_revision.wrapping_add(self.fold_revision);
        let folds = if self.transcript_open {
            &self.transcript_folds
        } else {
            &self.chat_folds
        };
        let expansion = |id| folds.get(&id).copied();
        if conversation.layout_with_expansion(&mut self.layout, request, expansion)
            || source_changed
        {
            for folds in [&mut self.chat_folds, &mut self.transcript_folds] {
                folds.retain(|id, _| conversation.block_positions.contains_key(id));
            }
            self.blocks.clear();
            self.prompt_rows.clear();
            let mut last_prompt_group = None;
            for (id, rows, expanded) in self.layout.retained_blocks() {
                if let Some(&index) = conversation.block_positions.get(&id) {
                    let block = &conversation.blocks[index];
                    if block.role == BlockRole::User && last_prompt_group != Some(block.group_id) {
                        self.prompt_rows.push(rows.start);
                        last_prompt_group = Some(block.group_id);
                    }
                }
                self.blocks.push(BlockRows { id, rows, expanded });
            }
        }
        self.viewport_height = height;
        self.layout.retained_lines(self.top(), height)
    }

    /// Return expanded display rows, without changing the primary layout or disclosure.
    pub(super) fn expanded_transcript(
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
    pub(super) fn input(&mut self, event: &RuntimeEvent, source: &ConversationSource) -> bool {
        if self.source.as_ref() != Some(source) {
            return false;
        }
        let RuntimeEvent::Key(key) = event else {
            return false;
        };
        let motion = match (self.transcript_open, key) {
            (_, KeyInput::MouseScrollUp) => ScrollMotion::Up(WHEEL_ROWS),
            (_, KeyInput::MouseScrollDown) => ScrollMotion::Down(WHEEL_ROWS),
            (false, KeyInput::PageUp) => ScrollMotion::Up(self.viewport_height.max(1)),
            (false, KeyInput::PageDown) => ScrollMotion::Down(self.viewport_height.max(1)),
            (true, KeyInput::Char('k')) => ScrollMotion::Up(1),
            (true, KeyInput::Char('j')) => ScrollMotion::Down(1),
            (true, KeyInput::Char('g')) => ScrollMotion::Start,
            (true, KeyInput::Char('G')) => ScrollMotion::End,
            (true, KeyInput::Char('{')) => ScrollMotion::PreviousPrompt,
            (true, KeyInput::Char('}')) => ScrollMotion::NextPrompt,
            _ => return false,
        };
        self.navigate(motion);
        true
    }

    pub(super) fn click_block(&mut self, row: u16, conversation: &ConversationView) -> BlockClick {
        let viewport_row = usize::from(row);
        if self.source.as_ref() != Some(conversation.source())
            || viewport_row >= self.viewport_height
        {
            return BlockClick::Ignored;
        }
        let top = self.top();
        let row = top.saturating_add(viewport_row);
        let Some(block) = self
            .block_at_or_before(row)
            .filter(|block| block.rows.contains(&row))
        else {
            return BlockClick::Ignored;
        };
        if let Some(path) = conversation.file_tool_path(block.id) {
            return BlockClick::OpenFile(path);
        }
        let Some(expanded) = block.expanded else {
            return BlockClick::Ignored;
        };
        let id = block.id;
        let folds = if self.transcript_open {
            &mut self.transcript_folds
        } else {
            &mut self.chat_folds
        };
        folds.insert(id, !expanded);
        self.fold_revision = self.fold_revision.wrapping_add(1);
        if matches!(self.position(), ScrollPosition::FollowTail) {
            let anchor = self.pin(top);
            *self.position_mut() = anchor;
        }
        BlockClick::Folded
    }

    fn navigate(&mut self, motion: ScrollMotion) {
        let top = self.top();
        let next = match motion {
            ScrollMotion::Start => Some(ScrollPosition::Start),
            ScrollMotion::End => Some(ScrollPosition::FollowTail),
            ScrollMotion::Up(rows) => self.scrolled(top.saturating_sub(rows)),
            ScrollMotion::Down(rows) => self.scrolled(top.saturating_add(rows)),
            ScrollMotion::PreviousPrompt => {
                let index = self.prompt_rows.partition_point(|&row| row < top);
                index
                    .checked_sub(1)
                    .and_then(|index| self.scrolled(self.prompt_rows[index]))
            }
            ScrollMotion::NextPrompt => {
                let index = self.prompt_rows.partition_point(|&row| row <= top);
                self.prompt_rows
                    .get(index)
                    .and_then(|&row| self.scrolled(row))
            }
        };
        if let Some(position) = next {
            *self.position_mut() = position;
        }
    }

    fn scrolled(&self, row: usize) -> Option<ScrollPosition> {
        let last_top = self.last_top();
        let row = row.min(last_top);
        if row == self.top() {
            // A taller viewport can temporarily clamp a manual anchor. A no-op must
            // not overwrite it, so a later resize can recover the original position.
            return None;
        }
        if row == last_top {
            return Some(ScrollPosition::FollowTail);
        }
        Some(self.pin(row))
    }

    fn block_at_or_before(&self, row: usize) -> Option<&BlockRows> {
        let index = self.blocks.partition_point(|block| block.rows.start <= row);
        self.blocks.get(index.checked_sub(1)?)
    }

    fn pin(&self, row: usize) -> ScrollPosition {
        let Some(block) = self.block_at_or_before(row) else {
            return ScrollPosition::Start;
        };
        let offset = if row < block.rows.end {
            AnchorRow::WithinBlock(row - block.rows.start)
        } else {
            AnchorRow::AfterBlock
        };
        ScrollPosition::Pinned(block.id, offset)
    }

    fn position(&self) -> ScrollPosition {
        if self.transcript_open {
            self.transcript_position
        } else {
            self.chat_position
        }
    }

    fn position_mut(&mut self) -> &mut ScrollPosition {
        if self.transcript_open {
            &mut self.transcript_position
        } else {
            &mut self.chat_position
        }
    }

    fn top(&self) -> usize {
        let last_top = self.last_top();
        match self.position() {
            ScrollPosition::FollowTail => last_top,
            ScrollPosition::Start => 0,
            ScrollPosition::Pinned(id, row) => self
                .blocks
                .iter()
                .find(|block| block.id == id)
                .map_or(0, |block| match row {
                    AnchorRow::WithinBlock(offset) => {
                        block.rows.start + offset.min(block.rows.len() - 1)
                    }
                    AnchorRow::AfterBlock => block.rows.end,
                })
                .min(last_top),
        }
    }

    fn last_top(&self) -> usize {
        self.blocks.last().map_or(0, |block| {
            block.rows.end.saturating_sub(self.viewport_height.max(1))
        })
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
            KeyInput::MouseClick { row } => {
                view.click_block(row, conversation) == BlockClick::Folded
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
            "prompt header\nline two\nline three\nline four\nexpanded marker",
        );
        let mut view = FullscreenView::default();
        let original = frame(&mut view, &conversation, 12);
        assert!(
            original
                .iter()
                .any(|row| row.text.contains("expanded marker"))
        );
        for row in [0, 1, 10, 12] {
            assert!(!key(&mut view, &conversation, KeyInput::MouseClick { row }));
        }
        let click = KeyInput::MouseClick { row: 2 };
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
    fn file_tool_click_opens_file_without_folding() {
        let mut conversation = ConversationView::default();
        for (tool, path) in [("Write", "new file.txt"), ("Edit", "existing.txt")] {
            conversation.project_tool_block(tool, serde_json::json!({ "path": path }).to_string());
        }
        let mut view = FullscreenView::default();
        for _ in 0..2 {
            let before = frame(&mut view, &conversation, 20);
            for path in ["new file.txt", "existing.txt"] {
                let row = before
                    .iter()
                    .position(|line| line.text.contains(path))
                    .unwrap();
                assert_eq!(
                    view.click_block(row as u16, &conversation),
                    BlockClick::OpenFile(path.to_owned())
                );
            }
            assert_eq!(frame(&mut view, &conversation, 20), before);
            view.toggle_transcript();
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
        let height = 6;
        let before = frame(&mut view, &conversation, height);
        let row = before
            .iter()
            .position(|row| row.text.contains("prompt header"))
            .unwrap();
        assert!(row > 0);
        assert!(key(
            &mut view,
            &conversation,
            KeyInput::MouseClick { row: row as u16 }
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

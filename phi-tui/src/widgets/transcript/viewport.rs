use crate::{KeyInput, RuntimeEvent, StyledLine, text::display_width};

use super::TranscriptTail;

type MouseCell = (u16, u16);

#[derive(Clone, Copy)]
enum Pointer {
    Pressed(MouseCell),
    Dragging(MouseCell, MouseCell),
    Selected(MouseCell, MouseCell),
}

#[derive(Clone, Copy)]
enum AnchorRow {
    WithinBlock(usize),
    AfterBlock,
}

#[derive(Default)]
enum ScrollPosition {
    #[default]
    FollowTail,
    Start,
    Anchored(u64, AnchorRow, AnchorMode),
}

#[derive(Clone, Copy)]
enum AnchorMode {
    Clamped,
    Exact,
}

/// Display-block metadata at a text hit in the viewport.
#[derive(Debug, PartialEq, Eq)]
pub struct TranscriptHit<'a> {
    pub block_id: u64,
    pub expanded: Option<bool>,
    pub input_link: Option<&'a str>,
}

/// Interaction with a window of retained display rows, independent of conversation policy.
#[derive(Default)]
pub struct TranscriptViewport {
    position: ScrollPosition,
    height: usize,
    pointer: Option<Pointer>,
}

impl TranscriptViewport {
    pub fn height(&self) -> usize {
        self.height
    }

    pub fn clear_selection(&mut self) {
        self.pointer = None;
    }

    pub fn top(&self, layout: &TranscriptTail) -> usize {
        let last_top = self.last_top(layout);
        match self.position {
            ScrollPosition::FollowTail => last_top,
            ScrollPosition::Start => 0,
            ScrollPosition::Anchored(id, offset, mode) => {
                let top = layout
                    .retained_block_rows(id)
                    .map_or(0, |rows| match offset {
                        AnchorRow::WithinBlock(offset) => {
                            rows.start + offset.min(rows.len().saturating_sub(1))
                        }
                        AnchorRow::AfterBlock => rows.end,
                    });
                match mode {
                    AnchorMode::Clamped => top.min(last_top),
                    AnchorMode::Exact => top,
                }
            }
        }
    }

    pub fn scroll_to_start(&mut self) {
        self.position = ScrollPosition::Start;
        self.clear_selection();
    }

    pub fn follow_tail(&mut self) {
        self.position = ScrollPosition::FollowTail;
        self.clear_selection();
    }

    pub fn scroll_to(&mut self, layout: &TranscriptTail, row: usize) {
        let last_top = self.last_top(layout);
        let top = self.top(layout);
        let limit = if top > last_top {
            layout.retained_row_count().saturating_sub(1)
        } else {
            last_top
        };
        let row = row.min(limit);
        if row == top {
            // Preserve anchors temporarily clamped by a taller viewport.
            return;
        }
        if row == last_top && top < last_top {
            self.follow_tail();
        } else {
            let mode = if row > last_top {
                AnchorMode::Exact
            } else {
                AnchorMode::Clamped
            };
            self.position = Self::anchor_at(layout, row, mode);
            self.clear_selection();
        }
    }

    /// Jump relative to the current top, or to the end when following the tail.
    /// The target becomes the top row even when it starts a partial last page.
    pub fn jump_to_row(
        &mut self,
        layout: &TranscriptTail,
        target: impl FnOnce(usize) -> Option<usize>,
    ) {
        let end = layout.retained_row_count();
        let origin = match self.position {
            ScrollPosition::FollowTail => end,
            _ => self.top(layout),
        };
        if let Some(row) = target(origin).filter(|&row| row < end) {
            self.position = Self::anchor_at(layout, row, AnchorMode::Exact);
            self.clear_selection();
        }
    }

    /// Stop following new rows, preserving the current top before a disclosure change.
    pub fn pin_top(&mut self, layout: &TranscriptTail) {
        if matches!(self.position, ScrollPosition::FollowTail) {
            self.position = Self::anchor_at(layout, self.top(layout), AnchorMode::Clamped);
        }
    }

    pub fn visible_lines(&mut self, layout: &TranscriptTail, height: usize) -> Vec<StyledLine> {
        if self.height != height {
            self.clear_selection();
            self.height = height;
        }
        let mut lines = layout.retained_lines(self.top(layout), self.height);
        if let Some(((first, left), (last, right))) = self.selection() {
            for (row, line) in lines
                .iter_mut()
                .enumerate()
                .take(usize::from(last) + 1)
                .skip(usize::from(first))
            {
                let start = if row == usize::from(first) {
                    usize::from(left)
                } else {
                    0
                };
                let end = if row == usize::from(last) {
                    usize::from(right) + 1
                } else {
                    usize::MAX
                };
                line.reverse_columns(start..end);
            }
        }
        lines
    }

    pub fn hit_block<'a>(
        &self,
        layout: &'a TranscriptTail,
        row: u16,
        column: u16,
    ) -> Option<TranscriptHit<'a>> {
        let row = self.logical_row(layout, row)?;
        let (block_id, rows, expanded, title_rows) = layout.retained_block_before(row)?;
        if !rows.contains(&row) {
            return None;
        }
        let line = Self::text_at(layout, row, column)?;
        Some(TranscriptHit {
            block_id,
            expanded,
            input_link: if row - rows.start < title_rows {
                line.link_at_column(usize::from(column))
            } else {
                None
            },
        })
    }

    /// Return a click and whether the highlight changed. `None` suspends mouse interaction.
    pub fn mouse(
        &mut self,
        layout: &TranscriptTail,
        event: Option<&RuntimeEvent>,
    ) -> (Option<MouseCell>, bool) {
        let before = self.selection();
        let mut click = None;
        self.pointer = match (event, self.pointer) {
            (Some(RuntimeEvent::Key(KeyInput::MouseDown { row, column })), _) => self
                .logical_row(layout, *row)
                .and_then(|logical_row| Self::text_at(layout, logical_row, *column))
                .map(|_| Pointer::Pressed((*row, *column))),
            (
                Some(RuntimeEvent::Key(KeyInput::MouseDrag { row, column })),
                Some(Pointer::Pressed(start) | Pointer::Dragging(start, _)),
            ) => Some(Pointer::Dragging(start, (*row, *column))),
            (
                Some(RuntimeEvent::Key(KeyInput::MouseUp { row, column })),
                Some(Pointer::Dragging(start, _)),
            ) => Some(Pointer::Selected(start, (*row, *column))),
            (
                Some(RuntimeEvent::Key(KeyInput::MouseUp { row, column })),
                Some(Pointer::Pressed(start)),
            ) => {
                click = (start == (*row, *column)).then_some(start);
                None
            }
            (
                None
                | Some(
                    RuntimeEvent::TerminalFocus(false)
                    | RuntimeEvent::Resize
                    | RuntimeEvent::Key(KeyInput::MouseCancel),
                ),
                _,
            ) => None,
            (_, selected @ Some(Pointer::Selected(..))) => selected,
            _ => None,
        };
        (click, self.selection() != before)
    }

    fn last_top(&self, layout: &TranscriptTail) -> usize {
        layout
            .retained_row_count()
            .saturating_sub(self.height.max(1))
    }

    fn anchor_at(layout: &TranscriptTail, row: usize, mode: AnchorMode) -> ScrollPosition {
        let Some((id, rows, ..)) = layout.retained_block_before(row) else {
            return ScrollPosition::Start;
        };
        let offset = if rows.contains(&row) {
            AnchorRow::WithinBlock(row - rows.start)
        } else {
            AnchorRow::AfterBlock
        };
        ScrollPosition::Anchored(id, offset, mode)
    }

    fn logical_row(&self, layout: &TranscriptTail, row: u16) -> Option<usize> {
        let row = usize::from(row);
        (row < self.height).then(|| self.top(layout) + row)
    }

    fn text_at(layout: &TranscriptTail, row: usize, column: u16) -> Option<&StyledLine> {
        let line = layout.retained_line(row)?;
        let start = display_width(&line.text[..line.text.len() - line.text.trim_start().len()]);
        let end = display_width(line.text.trim_end());
        (line.image.is_none() && (start..end).contains(&usize::from(column))).then_some(line)
    }

    fn selection(&self) -> Option<(MouseCell, MouseCell)> {
        match self.pointer {
            Some(Pointer::Dragging(start, end) | Pointer::Selected(start, end)) if start != end => {
                Some((start.min(end), start.max(end)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        BlockBody, TranscriptBlockView, TranscriptRenderRequest, line_texts, styled_block,
        transcript_item,
    };
    use super::*;
    use crate::ThemeColor;

    #[test]
    fn viewport_keeps_separator_anchor_after_an_earlier_block_grows() {
        let mut blocks = [
            styled_block("prefix"),
            styled_block("anchor"),
            styled_block("tail"),
        ];
        let ids = [30, 9, 18];
        let request = TranscriptRenderRequest {
            width: 20,
            row_budget: 1,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        };
        let mut layout = TranscriptTail::default();
        let mut viewport = crate::TranscriptViewport::default();
        layout.layout_with_expansion(
            ids.into_iter()
                .zip(&blocks)
                .map(|(id, block)| transcript_item(id, block)),
            request,
            |_| true,
            |_| None,
        );
        viewport.visible_lines(&layout, 1);
        let (_, rows, ..) = layout.retained_blocks().find(|(id, ..)| *id == 9).unwrap();
        viewport.scroll_to(&layout, rows.end);
        assert!(viewport.hit_block(&layout, 0, 0).is_none());

        blocks[0].body = BlockBody::Styled(vec![
            StyledLine::new("prefix", ThemeColor::Default),
            StyledLine::new("inserted row", ThemeColor::Default),
        ]);
        layout.layout_with_expansion(
            ids.into_iter()
                .zip(&blocks)
                .map(|(id, block)| TranscriptBlockView {
                    layout_revision: u64::from(id == 30),
                    ..transcript_item(id, block)
                }),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
            |_| true,
            |_| None,
        );
        assert_eq!(viewport.top(&layout), rows.end + 1);
        assert_eq!(
            line_texts(&viewport.visible_lines(&layout, 2)),
            ["", "tail"]
        );
        assert!(viewport.hit_block(&layout, 0, 0).is_none());
        assert_eq!(viewport.hit_block(&layout, 1, 0).unwrap().block_id, 18);
        assert!(viewport.hit_block(&layout, 1, 10).is_none());
    }
}

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use crate::render::{HistoryMeasure, IncrementalMarkdownState};
use crate::{HistoryBudget, HistoryFootprint, HistorySnapshot, StyledLine, ThemeColor};

use super::{
    BlockBody, BlockRender, BlockRole, PartFlow, TranscriptBlock, TranscriptBlockView,
    block_body_width, block_indent, block_separator, finalize_assistant_line,
    render_block_expansion, retain_render_tail,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptRenderRequest {
    pub width: u16,
    pub row_budget: usize,
    pub projection_revision: u64,
    pub theme_revision: u64,
    pub expansion_key_hint: Option<&'static str>,
    pub text_expansion_row_limit: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct MaterializedTranscript {
    pub logical_origin: usize,
    pub history_revision: u64,
    pub first_block: Option<u64>,
    pub retire_before: Option<u64>,
    pub lines: Vec<StyledLine>,
    pub history: HistorySnapshot,
    pub footprint: HistoryFootprint,
}

#[derive(Debug, Clone, Default)]
pub struct TranscriptTail {
    history_budget: HistoryBudget,
    history_revision: u64,
    retained_blocks: Vec<BlockRows>,
    retained_indices: HashMap<u64, usize>,
    cache: LayoutCache,
    incremental_markdown: HashMap<u64, IncrementalMarkdownLayout>,
    last_request: Option<TranscriptRenderRequest>,
    retained_history: HistorySnapshot,
    retained_footprint: HistoryFootprint,
    retire_before: Option<u64>,
    paint_tail: Option<Vec<StyledLine>>,
}

#[derive(Debug, Clone)]
struct BlockRows {
    row_start: usize,
    key: LayoutKey,
    footprint: HistoryFootprint,
    lines: Arc<[StyledLine]>,
    image_ids: Arc<[u32]>,
    disclosure: Option<bool>,
    title_rows: usize,
}

#[derive(Debug, Clone)]
struct IncrementalMarkdownLayout {
    content_epoch: u64,
    width: u16,
    theme_revision: u64,
    flow: PartFlow,
    markdown: IncrementalMarkdownState,
}

const DEFAULT_LAYOUT_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LayoutKey {
    id: u64,
    role: BlockRole,
    flow: PartFlow,
    layout_revision: u64,
    width: u16,
    theme_revision: u64,
    expansion_key_hint: Option<&'static str>,
    expanded: bool,
}

#[derive(Debug, Clone)]
struct CachedLayout {
    rendered: BlockRender,
    bytes: usize,
}

#[derive(Debug, Clone)]
struct LayoutCache {
    entries: HashMap<LayoutKey, CachedLayout>,
    order: VecDeque<LayoutKey>,
    bytes: usize,
    budget: usize,
}

impl Default for LayoutCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            budget: DEFAULT_LAYOUT_CACHE_BYTES,
        }
    }
}

impl TranscriptTail {
    pub fn set_history_budget(&mut self, budget: HistoryBudget) {
        if self.history_budget != budget {
            self.history_budget = budget;
            self.last_request = None;
        }
    }

    pub fn materialize<'a>(
        &mut self,
        blocks: impl DoubleEndedIterator<Item = TranscriptBlockView<'a>>,
        request: TranscriptRenderRequest,
    ) -> MaterializedTranscript {
        self.materialize_visible(blocks, request, |_| true)
    }

    /// Materialize the primary paint tail while keeping hidden IDs in display order.
    pub fn materialize_visible<'a>(
        &mut self,
        blocks: impl DoubleEndedIterator<Item = TranscriptBlockView<'a>>,
        request: TranscriptRenderRequest,
        visible: impl Fn(u64) -> bool,
    ) -> MaterializedTranscript {
        self.layout_with_expansion(blocks, request, visible, |_| None);
        let lines = self
            .paint_tail
            .get_or_insert_with(|| self.retained_history.tail(request.row_budget.max(1)))
            .clone();
        MaterializedTranscript {
            logical_origin: self.retained_history.rows().saturating_sub(lines.len()),
            history_revision: self.history_revision,
            first_block: self.retained_blocks.first().map(|block| block.key.id),
            retire_before: self.retire_before,
            lines,
            history: self.retained_history.clone(),
            footprint: self.retained_footprint,
        }
    }

    /// Share the retained layout without copying the primary paint tail or caches.
    pub fn fork_viewport(&self) -> Self {
        Self {
            history_budget: self.history_budget,
            history_revision: self.history_revision,
            retained_blocks: self.retained_blocks.clone(),
            retained_indices: self.retained_indices.clone(),
            last_request: self.last_request,
            retained_history: self.retained_history.clone(),
            retained_footprint: self.retained_footprint,
            retire_before: self.retire_before,
            ..Self::default()
        }
    }

    /// Prepare retained rows without copying a paint tail. Returns whether the layout
    /// was refreshed. Keep hidden block IDs in the input and advance the projection
    /// revision when visibility or disclosure changes.
    pub fn layout_with_expansion<'a>(
        &mut self,
        blocks: impl DoubleEndedIterator<Item = TranscriptBlockView<'a>>,
        request: TranscriptRenderRequest,
        visible: impl Fn(u64) -> bool,
        expansion: impl Fn(u64) -> Option<bool>,
    ) -> bool {
        if self.last_request == Some(request) {
            return false;
        }
        let (mut retained_blocks, footprint, retire_before) =
            self.select_history(blocks, request, visible, expansion);
        let history = history_snapshot(&mut retained_blocks, request.width);
        let width_changed = self
            .last_request
            .is_some_and(|old| old.width != request.width);
        let prefix = history.rows().saturating_sub(request.row_budget);
        if width_changed || self.history_replaced(&retained_blocks, prefix) {
            self.history_revision = self.history_revision.saturating_add(1);
        }
        self.retained_indices.clear();
        self.retained_indices.extend(
            retained_blocks
                .iter()
                .enumerate()
                .map(|(index, block)| (block.key.id, index)),
        );
        self.incremental_markdown
            .retain(|id, _| self.retained_indices.contains_key(id));
        self.retained_blocks = retained_blocks;
        self.retained_history = history;
        self.retained_footprint = footprint;
        self.retire_before = retire_before;
        self.paint_tail = None;
        self.last_request = Some(request);
        true
    }

    /// First retained ID in source order, even if its rows are currently hidden.
    pub fn retained_boundary(&self) -> Option<u64> {
        self.retire_before
    }

    /// Retained display block IDs, logical row ranges, and effective disclosure states.
    /// The final field counts the title rows at the start of each range.
    /// Ranges exclude separators and are relative to the retained layout, not the paint tail.
    pub fn retained_blocks(
        &self,
    ) -> impl Iterator<Item = (u64, std::ops::Range<usize>, Option<bool>, usize)> + '_ {
        self.retained_blocks.iter().map(BlockRows::metadata)
    }

    pub(in crate::widgets::transcript) fn retained_row_count(&self) -> usize {
        self.retained_history.rows()
    }

    pub(in crate::widgets::transcript) fn retained_block_rows(
        &self,
        id: u64,
    ) -> Option<std::ops::Range<usize>> {
        let &index = self.retained_indices.get(&id)?;
        Some(self.retained_blocks[index].rows())
    }

    pub(in crate::widgets::transcript) fn retained_block_before(
        &self,
        row: usize,
    ) -> Option<(u64, std::ops::Range<usize>, Option<bool>, usize)> {
        let index = self
            .retained_blocks
            .partition_point(|block| block.row_start <= row);
        self.retained_blocks
            .get(index.checked_sub(1)?)
            .map(BlockRows::metadata)
    }

    /// Copy a window of logical rows, including separators, from the retained layout.
    pub fn retained_lines(&self, start: usize, count: usize) -> Vec<StyledLine> {
        self.retained_history
            .row_chunks(start, count)
            .flatten()
            .cloned()
            .collect()
    }

    pub(in crate::widgets::transcript) fn retained_line(&self, row: usize) -> Option<&StyledLine> {
        self.retained_history.row_chunks(row, 1).next()?.first()
    }

    fn select_history<'a>(
        &mut self,
        blocks: impl DoubleEndedIterator<Item = TranscriptBlockView<'a>>,
        request: TranscriptRenderRequest,
        visible: impl Fn(u64) -> bool,
        expansion: impl Fn(u64) -> Option<bool>,
    ) -> (Vec<BlockRows>, HistoryFootprint, Option<u64>) {
        let previous = self
            .retained_blocks
            .iter()
            .map(|block| (block.key.id, block.clone()))
            .collect::<HashMap<_, _>>();
        let first = self.retire_before;
        let measure = HistoryMeasure::new(request.width);
        let separator = measure.line(&block_separator(request.width));
        let mut retained = Vec::new();
        let mut footprint = HistoryFootprint::default();
        let mut overflow = false;
        let mut newest = None;
        // Hiding the cutoff must not admit older blocks or evict the cutoff itself.
        let mut invisible_boundary = None;
        let mut remaining = self.history_budget.measurement_rows(request.width).max(1);
        let mut reached_first = false;
        for block in blocks.rev() {
            if reached_first {
                break;
            }
            reached_first = Some(block.id) == first;
            if !visible(block.id) {
                if reached_first {
                    invisible_boundary = first;
                }
                continue;
            }
            if remaining == 0 {
                break;
            }
            remaining -= 1;
            newest.get_or_insert(block.id);
            let Some(block) = self.retained_block(
                block,
                request,
                previous.get(&block.id),
                &measure,
                expansion(block.id),
            ) else {
                overflow = true;
                break;
            };
            if block.lines.is_empty() {
                if reached_first {
                    invisible_boundary = first;
                }
                continue;
            }
            let mut next = footprint.add(block.footprint);
            if !retained.is_empty() {
                next = next.add(separator);
            }
            if !self.history_budget.fits(next) {
                overflow = true;
                break;
            }
            footprint = next;
            retained.push(block);
        }
        if overflow && !previous.is_empty() {
            let target = self.history_budget.eviction_target();
            while retained.len() > 1 && !target.fits(footprint) {
                footprint = footprint
                    .subtract(retained.pop().unwrap().footprint)
                    .subtract(separator);
            }
        }
        retained.reverse();
        let retire_before = invisible_boundary
            .or_else(|| retained.first().map(|block| block.key.id))
            .or(newest);
        (retained, footprint, retire_before)
    }

    fn retained_block(
        &mut self,
        block: TranscriptBlockView<'_>,
        request: TranscriptRenderRequest,
        previous: Option<&BlockRows>,
        measure: &HistoryMeasure,
        expansion: Option<bool>,
    ) -> Option<BlockRows> {
        if source_bytes(block.block) > self.history_budget.resident_bytes {
            return None;
        }
        let rows = self.history_budget.measurement_rows(request.width).max(1);
        let expanded = expansion
            .filter(|_| block.block.is_collapsible())
            .unwrap_or_else(|| self.resolve_text_expansion(block, request, rows));
        let key = LayoutKey::new(block, request, expanded);
        let disclosure = block.block.is_collapsible().then_some(expanded);
        if let Some(previous) = previous.filter(|previous| previous.key == key) {
            return Some(previous.clone());
        }
        if let Some(previous) = previous.filter(|previous| {
            LayoutKey {
                expanded: previous.key.expanded,
                ..key
            } == previous.key
        }) {
            let rendered = self.layout_block(block, request, rows, key.expanded);
            return Some(BlockRows::new(
                key,
                previous.footprint,
                rendered,
                disclosure,
            ));
        }
        let mut rendered = self.layout_block(block, request, rows, true);
        if rendered.omitted_rows > 0 {
            return None;
        }
        let mut footprint = rendered.footprint(measure);
        if block.block.is_collapsible() {
            let collapsed = self.layout_block(block, request, rows, false);
            footprint = footprint.maximum(collapsed.footprint(measure));
            if !key.expanded {
                rendered = collapsed;
            }
        }
        footprint.resident_bytes +=
            std::mem::size_of::<BlockRows>() + 2 * std::mem::size_of::<Arc<[StyledLine]>>();
        Some(BlockRows::new(key, footprint, rendered, disclosure))
    }

    fn resolve_text_expansion(
        &mut self,
        block: TranscriptBlockView<'_>,
        request: TranscriptRenderRequest,
        row_budget: usize,
    ) -> bool {
        let Some(row_limit) = request.text_expansion_row_limit else {
            return block.block.is_expanded();
        };
        if !block.block.is_collapsible() || !matches!(block.block.body, BlockBody::Text(_)) {
            return block.block.is_expanded();
        }
        let rendered = self.layout_block(block, request, row_budget, true);
        rendered.omitted_rows == 0 && rendered.lines.len() <= row_limit
    }

    fn layout_block(
        &mut self,
        block: TranscriptBlockView<'_>,
        request: TranscriptRenderRequest,
        row_budget: usize,
        expanded: bool,
    ) -> BlockRender {
        let TranscriptRenderRequest {
            width,
            theme_revision,
            expansion_key_hint,
            ..
        } = request;
        let key = LayoutKey::new(block, request, expanded);
        self.cache
            .remove_block_revisions(block.id, block.layout_revision);
        if let BlockBody::Text(text) = &block.block.body
            && block.role == BlockRole::Assistant
            && block.block.indent == 0
        {
            return self.render_incremental_markdown(
                block,
                text,
                width,
                theme_revision,
                row_budget,
            );
        }
        if let Some(rendered) = self.cache.get(key, row_budget) {
            return rendered;
        }
        let rendered =
            render_block_expansion(block, width, expansion_key_hint, row_budget, expanded);
        self.cache.insert(key, rendered.clone());
        rendered
    }

    fn render_incremental_markdown(
        &mut self,
        block: TranscriptBlockView<'_>,
        text: &str,
        width: u16,
        theme_revision: u64,
        row_budget: usize,
    ) -> BlockRender {
        let flow = block.flow();
        let layout = self
            .incremental_markdown
            .entry(block.id)
            .or_insert_with(|| IncrementalMarkdownLayout {
                content_epoch: block.content_epoch,
                width,
                theme_revision,
                flow,
                markdown: IncrementalMarkdownState::default(),
            });
        if layout.content_epoch != block.content_epoch
            || layout.width != width
            || layout.theme_revision != theme_revision
            || layout.flow != flow
        {
            *layout = IncrementalMarkdownLayout {
                content_epoch: block.content_epoch,
                width,
                theme_revision,
                flow,
                markdown: IncrementalMarkdownState::default(),
            };
        }
        let body_width = block_body_width(width);
        let indent = block_indent();
        let measure = HistoryMeasure::new(width);
        let markdown = layout.markdown.render_tail(
            text.trim(),
            body_width,
            ThemeColor::Default,
            row_budget,
            |line, row| finalize_assistant_line(line, width, flow, row, &indent),
            |line| measure.line(line),
        );
        BlockRender {
            lines: markdown.lines,
            omitted_rows: markdown.omitted_rows,
            measured_footprint: Some(markdown.footprint),
            ..BlockRender::default()
        }
    }

    fn history_replaced(&self, next: &[BlockRows], prefix: usize) -> bool {
        if self.retained_blocks.is_empty() {
            return false;
        }
        if self.retained_blocks.first().map(|block| block.key.id)
            != next.first().map(|block| block.key.id)
        {
            return true;
        }
        if next.len() < self.retained_blocks.len() {
            return true;
        }
        self.retained_blocks.iter().zip(next).any(|(old, new)| {
            let count = prefix.saturating_sub(new.row_start).min(new.lines.len());
            old.key.id != new.key.id
                || old.key.expanded != new.key.expanded
                || old.key != new.key && old.lines.get(..count) != new.lines.get(..count)
        })
    }
}

impl BlockRows {
    fn new(
        key: LayoutKey,
        footprint: HistoryFootprint,
        rendered: BlockRender,
        disclosure: Option<bool>,
    ) -> Self {
        let BlockRender {
            lines, title_rows, ..
        } = rendered;
        let image_ids = lines
            .iter()
            .filter_map(|line| line.image.as_ref())
            .map(|image| image.id())
            .collect::<Vec<_>>()
            .into();
        Self {
            row_start: 0,
            key,
            footprint,
            lines: lines.into(),
            image_ids,
            disclosure,
            title_rows,
        }
    }

    fn rows(&self) -> std::ops::Range<usize> {
        self.row_start..self.row_start + self.lines.len()
    }

    fn metadata(&self) -> (u64, std::ops::Range<usize>, Option<bool>, usize) {
        (self.key.id, self.rows(), self.disclosure, self.title_rows)
    }
}

impl LayoutKey {
    fn new(
        block: TranscriptBlockView<'_>,
        request: TranscriptRenderRequest,
        expanded: bool,
    ) -> Self {
        Self {
            id: block.id,
            role: block.role,
            flow: block.flow(),
            layout_revision: block.layout_revision,
            width: request.width,
            theme_revision: request.theme_revision,
            expansion_key_hint: request.expansion_key_hint,
            expanded,
        }
    }
}

fn source_bytes(block: &TranscriptBlock) -> usize {
    let body = match &block.body {
        BlockBody::Text(text)
        | BlockBody::Thinking(text)
        | BlockBody::Output(text)
        | BlockBody::Group(text) => text.len(),
        BlockBody::OutputSections(sections) => {
            sections.iter().map(|section| section.text.len()).sum()
        }
        BlockBody::Prompt(text) | BlockBody::Log(text) => text.len(),
        BlockBody::Notify(message) => message.message.len(),
        BlockBody::Image(image) => image.fallback.len(),
        BlockBody::Styled(lines) => styled_lines_bytes(lines),
        BlockBody::Diff(diff) => diff
            .lines
            .iter()
            .map(|line| match line {
                crate::DiffLine::Change {
                    text, highlights, ..
                } => text
                    .len()
                    .saturating_add(std::mem::size_of_val(highlights.as_slice())),
                crate::DiffLine::Prefixed { text, .. } => text.len(),
                crate::DiffLine::Omitted => 0,
            })
            .fold(0usize, usize::saturating_add),
    };
    body.saturating_add(block.title.len())
        .saturating_add(block.title_suffix.iter().fold(0usize, |bytes, segment| {
            bytes.saturating_add(segment.text().len())
        }))
        .saturating_add(block.input.as_ref().map_or(0, String::len))
        .saturating_add(
            block
                .output_notice
                .as_ref()
                .map_or(0, |(text, _)| text.len()),
        )
        .saturating_add(block.detail_prefix.as_ref().map_or(0, String::len))
        .saturating_add(match &block.output_preview {
            super::OutputPreview::Excerpt(Some((_, label))) => label.len(),
            _ => 0,
        })
        .saturating_add(block.footer.as_ref().map_or(0, |footer| footer.text.len()))
}

fn history_snapshot(blocks: &mut [BlockRows], width: u16) -> HistorySnapshot {
    let separator: Arc<[StyledLine]> = vec![block_separator(width)].into();
    let mut chunks = Vec::with_capacity(blocks.len().saturating_mul(2));
    let mut image_ids = Vec::new();
    let mut row = 0;
    for block in blocks {
        if !chunks.is_empty() {
            chunks.push(separator.clone());
            row += separator.len();
        }
        block.row_start = row;
        row += block.lines.len();
        chunks.push(block.lines.clone());
        image_ids.extend(block.image_ids.iter().copied());
    }
    HistorySnapshot::new(chunks, image_ids)
}

impl LayoutCache {
    fn get(&mut self, key: LayoutKey, row_budget: usize) -> Option<BlockRender> {
        let rendered = self.entries.get(&key)?.rendered.clone();
        if rendered.omitted_rows > 0 && rendered.lines.len() < row_budget {
            return None;
        }
        self.touch(key);
        Some(retain_render_tail(rendered, row_budget))
    }

    fn insert(&mut self, key: LayoutKey, rendered: BlockRender) {
        let bytes = styled_lines_bytes(&rendered.lines)
            + std::mem::size_of::<CachedLayout>()
            + 2 * std::mem::size_of::<LayoutKey>();
        if bytes > self.budget {
            return;
        }
        if let Some(previous) = self.entries.insert(key, CachedLayout { rendered, bytes }) {
            self.bytes = self.bytes.saturating_sub(previous.bytes);
        }
        self.bytes += bytes;
        self.touch(key);
        while self.bytes > self.budget {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
        }
    }

    fn touch(&mut self, key: LayoutKey) {
        self.order.retain(|candidate| *candidate != key);
        self.order.push_back(key);
    }

    fn remove_block_revisions(&mut self, id: u64, layout_revision: u64) {
        let stale = self
            .entries
            .keys()
            .copied()
            .filter(|key| key.id == id && key.layout_revision != layout_revision)
            .collect::<Vec<_>>();
        for key in stale {
            if let Some(removed) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
            }
            self.order.retain(|candidate| *candidate != key);
        }
    }
}

fn styled_lines_bytes(lines: &[StyledLine]) -> usize {
    lines.iter().fold(0, |bytes, line| {
        let segment_bytes = line
            .segments
            .iter()
            .map(|segment| segment.heap_capacity() + std::mem::size_of_val(segment))
            .sum::<usize>();
        bytes + line.text.capacity() + segment_bytes + std::mem::size_of_val(line)
    })
}

#[cfg(test)]
mod tests {
    use super::super::super::{line_texts, styled_block, transcript_item, transcript_items};
    use super::super::render_assistant;
    use super::*;
    use crate::DiffView;

    #[test]
    fn source_budget_counts_split_input() {
        let mut block = TranscriptBlock::output("Tool");
        let input = "  first\n第二行 long input";
        block.input = Some(input.into());
        assert_eq!(source_bytes(&block), block.title.len() + input.len());
    }

    #[test]
    fn buffer_membership_uses_expanded_bytes_even_when_collapsed() {
        let mut blocks = (0..4)
            .map(|_| TranscriptBlock::output("tool"))
            .collect::<Vec<_>>();
        for block in &mut blocks {
            block.body = BlockBody::Output("first\nsecond".into());
        }
        let mut tail = TranscriptTail::default();
        let request = TranscriptRenderRequest {
            width: 80,
            row_budget: 7,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: Some("ctrl+o"),
            text_expansion_row_limit: None,
        };
        let cost = render_block_expansion(
            transcript_item(0, &blocks[0]),
            80,
            Some("ctrl+o"),
            100,
            true,
        )
        .footprint(&HistoryMeasure::new(80));
        let separator = HistoryMeasure::new(80).line(&block_separator(80));
        tail.set_history_budget(HistoryBudget {
            terminal_bytes: cost.terminal_bytes * 2 + separator.terminal_bytes,
            ..HistoryBudget::default()
        });
        let collapsed = tail.materialize(transcript_items(&blocks), request);
        assert_eq!(collapsed.first_block, Some(2));
        let cached_layouts = tail.cache.entries.len();
        for block in &mut blocks {
            block.set_expanded(true);
        }
        let expanded = tail.materialize(
            transcript_items(&blocks),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
        );
        assert_eq!(expanded.first_block, collapsed.first_block);
        assert_eq!(expanded.lines.len(), 7);
        assert_eq!(tail.cache.entries.len(), cached_layouts);
        assert_eq!(expanded.history_revision, collapsed.history_revision + 1);
        for block in &mut blocks {
            block.set_expanded(false);
        }
        let restored = tail.materialize(
            transcript_items(&blocks),
            TranscriptRenderRequest {
                projection_revision: 2,
                ..request
            },
        );
        assert_eq!(restored.first_block, collapsed.first_block);
        assert_eq!(restored.lines, collapsed.lines);
        assert_eq!(restored.footprint, collapsed.footprint);
        assert_eq!(expanded.footprint, collapsed.footprint);
        assert_eq!(restored.history_revision, expanded.history_revision + 1);
        assert_eq!(tail.cache.entries.len(), cached_layouts);
        assert!(tail.cache.bytes <= tail.cache.budget);
    }

    #[test]
    fn large_expansion_keeps_history_beyond_the_paint_tail() {
        let mut block = TranscriptBlock::output("tool");
        let mut tail = TranscriptTail::default();
        let request = TranscriptRenderRequest {
            width: 40,
            row_budget: 5,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        };

        let first = tail.materialize(std::iter::once(transcript_item(1, &block)), request);
        assert_eq!(first.logical_origin, 0);

        block.body = BlockBody::Diff(DiffView::from_prefixed_text(
            &(0..1_000)
                .map(|index| format!("+line {index}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ));
        block.set_expanded(true);
        let second = tail.materialize(
            std::iter::once(TranscriptBlockView {
                id: 1,
                layout_revision: 1,
                content_epoch: 0,
                role: BlockRole::Event,
                starts_group: true,
                block: &block,
            }),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
        );

        assert_eq!(
            second.logical_origin,
            second.history.rows() - request.row_budget
        );
        assert!(second.logical_origin > 0);
        assert_eq!(second.history_revision, first.history_revision + 1);
    }

    #[test]
    fn materialized_rows_stay_fitted_across_cache_hits_and_resize() {
        for body in [
            BlockBody::Text("**history** 中文 e\u{301}".into()),
            BlockBody::Prompt("prompt 中文".into()),
            BlockBody::Log("first line\nsecond line".into()),
            BlockBody::Styled(vec![StyledLine::rich_segments([
                crate::StyledSegment::new("styled 中文", ThemeColor::Success)
                    .with_link_uri(Some("https://example.com".into())),
            ])]),
            BlockBody::Diff(DiffView::from_prefixed_text("+added 中文\n-removed")),
        ] {
            for (indent, role) in [
                (0, BlockRole::Event),
                (1, BlockRole::Event),
                (0, BlockRole::Assistant),
                (1, BlockRole::Assistant),
            ] {
                let block = TranscriptBlock {
                    body: body.clone(),
                    indent,
                    ..TranscriptBlock::text("")
                };
                let mut tail = TranscriptTail::default();
                for width in [80, 4, 24, 0, 8, 80] {
                    let request = TranscriptRenderRequest {
                        width,
                        row_budget: 128,
                        projection_revision: 0,
                        theme_revision: 0,
                        expansion_key_hint: Some("ctrl+o"),
                        text_expansion_row_limit: None,
                    };
                    let fresh = tail.materialize(
                        std::iter::once(TranscriptBlockView {
                            role,
                            ..transcript_item(1, &block)
                        }),
                        request,
                    );
                    let cached = tail.materialize(
                        std::iter::once_with(|| panic!("cache hit consumed blocks")),
                        request,
                    );
                    assert_eq!(cached.lines, fresh.lines);
                    for line in &cached.lines {
                        assert_eq!(*line, line.clone().fit(width), "width {width}");
                    }
                }
            }
        }
    }

    #[test]
    fn transcript_tail_reuses_unchanged_projection_and_invalidates_changed_block() {
        let mut blocks = vec![styled_block("one")];
        let mut tail = TranscriptTail::default();
        let request = TranscriptRenderRequest {
            width: 20,
            row_budget: 2,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        };
        let first = tail.materialize(transcript_items(&blocks), request);
        let cached = tail.materialize(
            std::iter::once_with(|| panic!("cached render consumed transcript items")),
            request,
        );
        assert_eq!(line_texts(&cached.lines), line_texts(&first.lines));

        blocks[0].body = BlockBody::Styled(vec![StyledLine::new("two", ThemeColor::Default)]);
        let updated = tail.materialize(
            blocks.iter().map(|block| TranscriptBlockView {
                id: 0,
                layout_revision: 1,
                content_epoch: 1,
                role: BlockRole::Event,
                starts_group: true,
                block,
            }),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
        );
        assert_eq!(line_texts(&updated.lines), ["two"]);
        assert_eq!(tail.cache.entries.len(), 1);
        assert!(
            tail.cache
                .entries
                .keys()
                .all(|key| key.layout_revision == 1)
        );
    }

    #[test]
    fn viewport_shares_retained_rows_without_building_a_paint_tail() {
        let mut blocks = [styled_block("first"), styled_block("second")];
        let request = TranscriptRenderRequest {
            width: 20,
            row_budget: 1,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        };
        let mut primary = TranscriptTail::default();
        let painted = primary.materialize(transcript_items(&blocks), request);
        let mut viewer = primary.fork_viewport();
        assert!(viewer.cache.entries.is_empty());
        assert!(Arc::ptr_eq(
            &primary.retained_history.chunks()[0],
            &viewer.retained_history.chunks()[0],
        ));
        assert_eq!(line_texts(&painted.lines), ["second"]);

        blocks[1] = styled_block("updated");
        viewer.layout_with_expansion(
            transcript_items(&blocks).map(|block| TranscriptBlockView {
                layout_revision: u64::from(block.id == 1),
                ..block
            }),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
            |_| true,
            |_| None,
        );
        assert!(viewer.paint_tail.is_none());
        assert_eq!(
            line_texts(&viewer.retained_lines(0, 3)),
            ["first", "", "updated"]
        );
        assert_eq!(
            viewer
                .retained_blocks()
                .map(|(_, rows, ..)| rows)
                .collect::<Vec<_>>(),
            [0..1, 2..3],
        );
        assert_eq!(line_texts(&primary.retained_lines(2, 1)), ["second"]);
    }

    #[test]
    fn oversized_source_is_rejected_before_layout_without_pinning_old_history() {
        let blocks = vec![
            styled_block("old"),
            TranscriptBlock::text("x".repeat(1_000)),
        ];
        let mut tail = TranscriptTail::default();
        tail.set_history_budget(HistoryBudget {
            resident_bytes: 128,
            ..HistoryBudget::default()
        });
        let rendered = tail.materialize(
            transcript_items(&blocks),
            TranscriptRenderRequest {
                width: 80,
                row_budget: 24,
                projection_revision: 0,
                theme_revision: 0,
                expansion_key_hint: None,
                text_expansion_row_limit: None,
            },
        );
        assert!(rendered.lines.is_empty());
        assert_eq!(rendered.first_block, None);
        assert_eq!(rendered.retire_before, Some(1));
        assert!(tail.cache.entries.is_empty());
    }

    #[test]
    fn editing_history_outside_the_paint_tail_requests_replacement() {
        let mut blocks = vec![styled_block("old prefix"), styled_block("tail")];
        let mut tail = TranscriptTail::default();
        let request = TranscriptRenderRequest {
            width: 80,
            row_budget: 1,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        };
        let first = tail.materialize(transcript_items(&blocks), request);
        blocks[0] = styled_block("new prefix");
        let updated = tail.materialize(
            blocks
                .iter()
                .enumerate()
                .map(|(index, block)| TranscriptBlockView {
                    layout_revision: u64::from(index == 0),
                    ..transcript_item(index as u64, block)
                }),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
        );
        assert_eq!(first.lines, updated.lines);
        assert_eq!(updated.history_revision, first.history_revision + 1);
    }

    #[test]
    fn retained_boundary_uses_display_order_not_numeric_block_ids() {
        let blocks = [
            (90, styled_block("retired prefix")),
            (20, styled_block("retained first")),
            (5, styled_block("older notification id")),
            (30, styled_block("newest output")),
        ];
        let mut tail = TranscriptTail::default();
        let request = TranscriptRenderRequest {
            width: 80,
            row_budget: 20,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        };
        let first = tail.materialize(
            blocks[1..]
                .iter()
                .map(|(id, block)| transcript_item(*id, block)),
            request,
        );
        let next = tail.materialize(
            blocks.iter().map(|(id, block)| transcript_item(*id, block)),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
        );
        assert_eq!(next.first_block, Some(20));
        assert_eq!(next.history_revision, first.history_revision);
        assert_eq!(next.lines, first.lines);
    }

    #[test]
    fn overflow_evicts_in_batches_and_reuses_unchanged_blocks_without_layout_cache() {
        let mut blocks = (0..20).map(|_| styled_block("line")).collect::<Vec<_>>();
        let mut tail = TranscriptTail::default();
        let row_bytes = HistoryMeasure::new(80)
            .line(&block_separator(80))
            .terminal_bytes;
        let budget = HistoryBudget {
            terminal_bytes: row_bytes * 39,
            ..HistoryBudget::default()
        };
        tail.set_history_budget(budget);
        let request = TranscriptRenderRequest {
            width: 80,
            row_budget: 4,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        };
        let initial = tail.materialize(transcript_items(&blocks), request);
        assert_eq!(initial.first_block, Some(0));
        let unchanged = tail.retained_blocks.last().unwrap().lines.clone();
        tail.cache = LayoutCache {
            budget: 1,
            ..LayoutCache::default()
        };
        blocks.push(styled_block("line"));
        let evicted = tail.materialize(
            transcript_items(&blocks),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
        );
        assert!(evicted.first_block.unwrap() > 1);
        assert!(budget.eviction_target().fits(evicted.footprint));
        assert!(Arc::ptr_eq(
            &unchanged,
            &tail.retained_blocks[tail.retained_blocks.len() - 2].lines
        ));
        blocks.push(styled_block("line"));
        let appended = tail.materialize(
            transcript_items(&blocks),
            TranscriptRenderRequest {
                projection_revision: 2,
                ..request
            },
        );
        assert_eq!(appended.first_block, evicted.first_block);
        assert_eq!(appended.history_revision, evicted.history_revision);
        assert_eq!(appended.lines.len(), request.row_budget);
        assert!(budget.fits(appended.footprint));
    }

    #[test]
    fn incremental_assistant_rows_and_reservations_match_full_rendering() {
        let mut snapshots = Vec::new();
        let mut source = String::new();
        for paragraph in [
            "中文 **e\u{301}** 👩‍💻 [link](https://example.com)",
            "> quoted text\n> next line",
            "- first\n- second",
            "```rust\nvalue[index]\n```",
            "| A | B |\n| - | - |\n| 中文 | e\u{301} |",
            "read [the docs][docs]",
            "[docs]: https://example.com",
        ] {
            if !source.is_empty() {
                source.push_str("\n\n");
            }
            source.push_str(paragraph);
            snapshots.push(source.clone());
        }
        for width in [0, 4, 40, 120] {
            for starts_group in [false, true] {
                let mut tail = TranscriptTail::default();
                let mut revision = 0;
                for (epoch, sources) in [(0, &snapshots), (1, &snapshots)] {
                    for source in sources {
                        let block = TranscriptBlock::text(source.as_str());
                        let view = TranscriptBlockView {
                            id: 1,
                            layout_revision: revision,
                            content_epoch: epoch,
                            role: BlockRole::Assistant,
                            starts_group,
                            block: &block,
                        };
                        for row_budget in [8, 2, 128, 8] {
                            let actual = tail.render_incremental_markdown(
                                view, source, width, epoch, row_budget,
                            );
                            let expected = render_assistant(source, width, view.flow(), row_budget);
                            assert_eq!(
                                actual.lines, expected.lines,
                                "width={width}, rows={row_budget}"
                            );
                            assert_eq!(actual.omitted_rows, expected.omitted_rows);
                            let measure = HistoryMeasure::new(width);
                            let measured = actual
                                .lines
                                .iter()
                                .fold(HistoryFootprint::default(), |total, line| {
                                    total.add(measure.line(line))
                                });
                            assert_eq!(actual.footprint(&measure), measured);
                            assert_eq!(
                                actual.footprint(&measure).terminal_bytes,
                                expected.footprint(&measure).terminal_bytes
                            );
                        }
                        revision += 1;
                    }
                }
            }
        }
    }

    #[test]
    fn finalized_markdown_resets_on_layout_context_changes() {
        let source = "中文 **e\u{301}**\n\nsecond paragraph\n\ntail";
        let block = TranscriptBlock::text(source);
        let mut tail = TranscriptTail::default();
        for (width, theme, starts_group) in [
            (120, 0, true),
            (120, 0, false),
            (40, 0, false),
            (40, 1, false),
            (40, 1, true),
            (120, 1, true),
        ] {
            let view = TranscriptBlockView {
                id: 1,
                layout_revision: 0,
                content_epoch: 0,
                role: BlockRole::Assistant,
                starts_group,
                block: &block,
            };
            let actual = tail.render_incremental_markdown(view, source, width, theme, 128);
            let expected = render_assistant(source, width, view.flow(), 128);
            assert_eq!(actual.lines, expected.lines);
            assert_eq!(actual.omitted_rows, expected.omitted_rows);
            let measure = HistoryMeasure::new(width);
            assert_eq!(
                actual.footprint(&measure).terminal_bytes,
                expected.footprint(&measure).terminal_bytes
            );
        }
    }

    #[test]
    fn content_epoch_resets_incremental_markdown_source() {
        let mut block = TranscriptBlock::text("first paragraph\n\ntail");
        let mut tail = TranscriptTail::default();
        let request = TranscriptRenderRequest {
            width: 40,
            row_budget: 20,
            projection_revision: 0,
            theme_revision: 0,
            expansion_key_hint: None,
            text_expansion_row_limit: None,
        };
        tail.materialize(
            std::iter::once(TranscriptBlockView {
                id: 1,
                layout_revision: 0,
                content_epoch: 0,
                role: BlockRole::Assistant,
                starts_group: true,
                block: &block,
            }),
            request,
        );

        block.body = BlockBody::Text("replacement text\n\nnext".into());
        let replaced = tail.materialize(
            std::iter::once(TranscriptBlockView {
                id: 1,
                layout_revision: 1,
                content_epoch: 1,
                role: BlockRole::Assistant,
                starts_group: true,
                block: &block,
            }),
            TranscriptRenderRequest {
                projection_revision: 1,
                ..request
            },
        );

        assert!(
            line_texts(&replaced.lines)
                .iter()
                .any(|line| line.ends_with("replacement text"))
        );
        assert!(
            line_texts(&replaced.lines)
                .iter()
                .all(|line| !line.contains("first paragraph"))
        );
    }
}

use std::{borrow::Cow, collections::VecDeque, ops::Range};

use crate::render::{HistoryMeasure, render_markdown_tail};
use crate::text::{display_width, wrap, wrap_head, wrap_head_slices, wrap_tail};
use crate::widgets::diff::render_diff_tail;
use crate::{HistoryFootprint, RenderContext, StyledSegment, ThemeColor, Widget};

use super::{
    BlockBody, BlockRole, BlockStatus, DiffView, ImageBlock, NotifyMessage, OutputPreview,
    OutputSection, StyledLine, Transcript, TranscriptBlock, TranscriptBlockView,
};

#[path = "tail.rs"]
mod tail;

pub use tail::{MaterializedTranscript, TranscriptRenderRequest, TranscriptTail};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PartFlow {
    Start,
    Continue,
}

fn render_transcript<'a>(
    blocks: impl IntoIterator<Item = TranscriptBlockView<'a>>,
    width: u16,
    expansion_key_hint: Option<&str>,
) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    for block in blocks {
        let rendered = render_block(block, width, expansion_key_hint, usize::MAX).lines;
        if rendered.is_empty() {
            continue;
        }
        if !lines.is_empty() {
            lines.push(block_separator(width));
        }
        lines.extend(rendered);
    }
    lines
}

fn block_separator(width: u16) -> StyledLine {
    StyledLine::new(String::new(), ThemeColor::Default).fit(width)
}

#[derive(Debug, Clone, Default)]
struct BlockRender {
    lines: Vec<StyledLine>,
    omitted_rows: usize,
    measured_footprint: Option<HistoryFootprint>,
    title_rows: usize,
}

impl BlockRender {
    fn footprint(&self, measure: &HistoryMeasure) -> HistoryFootprint {
        if let Some(mut footprint) = self.measured_footprint {
            // Cloning cached rows can change their allocation capacities.
            footprint.resident_bytes = crate::render::resident_lines_bytes(&self.lines);
            return footprint;
        }
        self.lines
            .iter()
            .fold(HistoryFootprint::default(), |total, line| {
                total.add(measure.line(line))
            })
    }
}

struct TailBuffer {
    lines: VecDeque<StyledLine>,
    total_rows: usize,
    row_budget: usize,
    title_rows: usize,
}

impl TailBuffer {
    fn new(row_budget: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            total_rows: 0,
            row_budget: row_budget.max(1),
            title_rows: 0,
        }
    }

    fn omit_rows(&mut self, rows: usize) {
        self.total_rows = self.total_rows.saturating_add(rows);
    }

    fn push(&mut self, line: StyledLine) {
        self.total_rows = self.total_rows.saturating_add(1);
        self.lines.push_back(line);
        if self.lines.len() > self.row_budget {
            self.lines.pop_front();
        }
    }

    fn extend(&mut self, lines: impl IntoIterator<Item = StyledLine>) {
        for line in lines {
            self.push(line);
        }
    }

    fn extend_title(&mut self, lines: impl IntoIterator<Item = StyledLine>) {
        self.extend(lines);
        self.title_rows = self.total_rows;
    }

    fn finish(self) -> BlockRender {
        let lines = self.lines.into_iter().collect::<Vec<_>>();
        let omitted_rows = self.total_rows.saturating_sub(lines.len());
        BlockRender {
            omitted_rows,
            title_rows: self.title_rows.saturating_sub(omitted_rows),
            lines,
            ..BlockRender::default()
        }
    }
}

fn retain_block_tail(lines: Vec<StyledLine>, row_budget: usize) -> BlockRender {
    retain_render_tail(
        BlockRender {
            lines,
            ..BlockRender::default()
        },
        row_budget,
    )
}

fn retain_render_tail(mut rendered: BlockRender, row_budget: usize) -> BlockRender {
    let dropped = rendered.lines.len().saturating_sub(row_budget);
    if dropped > 0 {
        rendered.lines = rendered.lines.split_off(dropped);
        rendered.title_rows = rendered.title_rows.saturating_sub(dropped);
        rendered.measured_footprint = None;
        rendered.omitted_rows = rendered.omitted_rows.saturating_add(dropped);
    }
    rendered
}

fn render_block(
    block: TranscriptBlockView<'_>,
    width: u16,
    expansion_key_hint: Option<&str>,
    row_budget: usize,
) -> BlockRender {
    render_block_expansion(
        block,
        width,
        expansion_key_hint,
        row_budget,
        block.block.is_expanded(),
    )
}

fn render_block_expansion(
    block: TranscriptBlockView<'_>,
    width: u16,
    expansion_key_hint: Option<&str>,
    row_budget: usize,
    expanded: bool,
) -> BlockRender {
    if let BlockBody::Text(text) = &block.block.body
        && block.role == BlockRole::Assistant
        && block.block.indent == 0
    {
        return render_assistant(text, width, block.flow(), row_budget);
    }
    let prefix = "  ".repeat(block.block.indent);
    let inner_width = (width as usize)
        .saturating_sub(display_width(&prefix))
        .max(8) as u16;
    let mut rendered = match &block.block.body {
        BlockBody::Output(output) => render_output(
            block.block,
            output,
            expanded,
            inner_width,
            expansion_key_hint,
            row_budget,
        ),
        BlockBody::OutputSections(sections) => {
            let output = render_output_sections(sections, expanded);
            render_output(
                block.block,
                &output,
                expanded,
                inner_width,
                expansion_key_hint,
                row_budget,
            )
        }
        BlockBody::Group(output) => render_group(
            block.block,
            output,
            expanded,
            inner_width,
            expansion_key_hint,
            row_budget,
        ),
        BlockBody::Diff(diff) => render_diff(block.block, diff, expanded, inner_width, row_budget),
        BlockBody::Prompt(text) => render_prompt(
            block.block,
            block.role,
            text,
            expanded,
            inner_width,
            expansion_key_hint,
            row_budget,
        ),
        BlockBody::Thinking(text) => render_thinking(
            block.block,
            text,
            expanded,
            inner_width,
            expansion_key_hint,
            row_budget,
        ),
        BlockBody::Log(text) => render_log(text, inner_width, row_budget),
        BlockBody::Styled(lines) => render_styled(lines, inner_width, row_budget),
        BlockBody::Text(text) if block.block.is_collapsible() => render_collapsible_text(
            block,
            text,
            expanded,
            inner_width,
            expansion_key_hint,
            row_budget,
        ),
        BlockBody::Text(text) => render_text(
            block_prefix(block.role),
            text,
            inner_width,
            block_color(block.role),
            row_budget,
        ),
        BlockBody::Notify(message) => render_notification(message, inner_width, row_budget),
        BlockBody::Image(image) => retain_block_tail(
            render_image_block(block.role, block.flow(), image, inner_width),
            row_budget,
        ),
    };
    if let Some((notice, color)) = &block.block.output_notice {
        let indent = block_indent();
        let (rows, total) = wrap_tail(notice, block_body_width(inner_width) as usize, row_budget);
        rendered.omitted_rows = rendered.omitted_rows.saturating_add(total - rows.len());
        rendered.lines.extend(rows.into_iter().map(|row| {
            StyledLine::new(row, *color)
                .prepend_segment(indent.as_str(), ThemeColor::Default)
                .fit(inner_width)
        }));
    }
    if let Some(footer) = &block.block.footer {
        rendered.lines.push(footer.clone().fit(inner_width));
    }
    if block.block.output_notice.is_some() || block.block.footer.is_some() {
        rendered = retain_render_tail(rendered, row_budget);
    }
    if prefix.is_empty() {
        if inner_width != width {
            for line in &mut rendered.lines {
                line.fit_mut(width);
            }
        }
        return rendered;
    }
    BlockRender {
        lines: rendered
            .lines
            .into_iter()
            .map(|line| {
                line.prepend_segment(prefix.as_str(), ThemeColor::Default)
                    .fit(width)
            })
            .collect(),
        omitted_rows: rendered.omitted_rows,
        title_rows: rendered.title_rows,
        ..BlockRender::default()
    }
}

fn render_styled(lines: &[StyledLine], width: u16, row_budget: usize) -> BlockRender {
    let total_rows = lines.len();
    let lines = lines
        .iter()
        .rev()
        .take(row_budget)
        .cloned()
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|line| line.fit(width))
        .collect::<Vec<_>>();
    BlockRender {
        omitted_rows: total_rows.saturating_sub(lines.len()),
        lines,
        ..BlockRender::default()
    }
}

impl TranscriptBlockView<'_> {
    fn flow(self) -> PartFlow {
        if self.starts_group {
            PartFlow::Start
        } else {
            PartFlow::Continue
        }
    }
}

impl Widget for Transcript {
    type Action = ();

    fn render(&self, context: &RenderContext<'_>) -> Vec<StyledLine> {
        let area = context.area;
        let width = area.width;
        render_transcript(
            self.groups.iter().flat_map(|group| {
                group
                    .blocks
                    .iter()
                    .enumerate()
                    .map(|(index, block)| TranscriptBlockView {
                        id: 0,
                        layout_revision: 0,
                        content_epoch: 0,
                        role: group.role,
                        starts_group: index == 0,
                        block,
                    })
            }),
            width,
            self.expansion_key_hint.as_deref(),
        )
    }
}

fn block_prefix(role: BlockRole) -> &'static str {
    match role {
        BlockRole::User => ">",
        BlockRole::Assistant => "",
        BlockRole::System => "system",
        BlockRole::Event => "⏺",
        BlockRole::Error => "",
    }
}

fn block_color(role: BlockRole) -> ThemeColor {
    match role {
        BlockRole::Event => ThemeColor::Title,
        BlockRole::System => ThemeColor::Dim,
        BlockRole::Error => ThemeColor::Error,
        BlockRole::User | BlockRole::Assistant => ThemeColor::Default,
    }
}

const BLOCK_PREFIX: &str = "⏺  ";

fn block_indent() -> String {
    " ".repeat(display_width(BLOCK_PREFIX))
}

fn block_body_width(width: u16) -> u16 {
    (width as usize)
        .saturating_sub(display_width(BLOCK_PREFIX))
        .max(8) as u16
}

fn render_assistant(text: &str, width: u16, flow: PartFlow, row_budget: usize) -> BlockRender {
    let row_budget = row_budget.max(1);
    let body_width = block_body_width(width);
    let markdown = render_markdown_tail(text.trim(), body_width, ThemeColor::Default, row_budget);
    render_assistant_markdown(markdown, width, flow, row_budget)
}

fn render_assistant_markdown(
    markdown: crate::render::MarkdownTail,
    width: u16,
    flow: PartFlow,
    row_budget: usize,
) -> BlockRender {
    let row_budget = row_budget.max(1);
    let indent = block_indent();
    let omitted_rows = markdown.omitted_rows;
    let total_rows = omitted_rows + markdown.lines.len();
    let omitted_rows = total_rows.saturating_sub(row_budget);
    let mut lines = Vec::new();
    lines.extend(markdown.lines.into_iter().enumerate().map(|(index, line)| {
        finalize_assistant_line(line, width, flow, omitted_rows + index, &indent)
    }));
    BlockRender {
        lines,
        omitted_rows,
        ..BlockRender::default()
    }
}

fn finalize_assistant_line(
    line: StyledLine,
    width: u16,
    flow: PartFlow,
    row: usize,
    indent: &str,
) -> StyledLine {
    let prefix = if row == 0 && flow == PartFlow::Start {
        BLOCK_PREFIX
    } else {
        indent
    };
    line.prepend_segment(prefix, ThemeColor::Default).fit(width)
}

fn render_text(
    prefix: &str,
    text: &str,
    width: u16,
    color: ThemeColor,
    row_budget: usize,
) -> BlockRender {
    let label = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix} ")
    };
    let body_width = (width as usize)
        .saturating_sub(display_width(&label))
        .max(8);
    let (wrapped, wrapped_rows) = wrap_tail(text, body_width, row_budget);
    let mut retained = TailBuffer::new(row_budget);
    retained.omit_rows(wrapped_rows.saturating_sub(wrapped.len()));
    let first_index = wrapped_rows.saturating_sub(wrapped.len());
    retained.extend(wrapped.into_iter().enumerate().map(|(offset, line)| {
        let rendered = if first_index + offset == 0 {
            format!("{label}{line}")
        } else {
            format!("{}{line}", " ".repeat(label.len()))
        };
        StyledLine::new(rendered, color).fit(width)
    }));
    retained.finish()
}

fn render_collapsible_text(
    block: TranscriptBlockView<'_>,
    text: &str,
    expanded: bool,
    width: u16,
    expansion_key_hint: Option<&str>,
    row_budget: usize,
) -> BlockRender {
    let role = block.role;
    if expanded {
        let mut rendered = render_text(
            block_prefix(role),
            text,
            width,
            block_color(role),
            row_budget,
        );
        rendered.title_rows = usize::from(rendered.omitted_rows == 0 && !rendered.lines.is_empty());
        return rendered;
    }

    const TEXT_PREVIEW_ROWS: usize = 5;
    let label = match block_prefix(role) {
        "" => String::new(),
        prefix => format!("{prefix} "),
    };
    let label_width = display_width(&label);
    let body_width = (width as usize).saturating_sub(label_width).max(8);
    let (rows, total_rows) = wrap_head(text, body_width, TEXT_PREVIEW_ROWS);
    let hidden_rows = total_rows.saturating_sub(rows.len());
    let indent = " ".repeat(label_width);
    let mut rendered = BlockRender {
        title_rows: usize::from(!rows.is_empty()),
        lines: rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let prefix = if index == 0 { &label } else { &indent };
                StyledLine::new(format!("{prefix}{row}"), block_color(role)).fit(width)
            })
            .collect(),
        ..BlockRender::default()
    };
    rendered.lines.extend(render_disclosure_summary(
        block.block.detail_prefix.as_deref(),
        block.block.disclosure_summary,
        &indent,
        hidden_rows,
        expansion_key_hint,
        width,
    ));
    retain_render_tail(rendered, row_budget)
}

fn render_image_block(
    role: BlockRole,
    flow: PartFlow,
    image: &ImageBlock,
    width: u16,
) -> Vec<StyledLine> {
    let mut lines = Vec::new();
    let prefix = match flow {
        PartFlow::Start => block_prefix(role),
        PartFlow::Continue => "",
    };
    let label = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix} ")
    };
    let line = if let Some(image) = &image.image {
        StyledLine::image(image.clone())
    } else {
        StyledLine::new(&image.fallback, block_color(role))
    };
    lines.push(line.prepend_segment(label, block_color(role)).fit(width));
    lines
}

fn render_prompt(
    entry: &TranscriptBlock,
    role: BlockRole,
    text: &str,
    expanded: bool,
    width: u16,
    expansion_key_hint: Option<&str>,
    row_budget: usize,
) -> BlockRender {
    let prefix = block_prefix(role);
    let label = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix} ")
    };
    let mut retained = TailBuffer::new(row_budget);
    retained.extend_title([StyledLine::segments([
        (label, block_color(role)),
        (entry.title.clone(), block_color(role)),
        (
            expansion_hint(expanded, expansion_key_hint),
            ThemeColor::Dim,
        ),
    ])
    .fit(width)]);
    if expanded && !text.trim().is_empty() {
        let markdown = render_markdown_tail(text.trim(), width, ThemeColor::Dim, row_budget);
        retained.omit_rows(markdown.omitted_rows);
        retained.extend(markdown.lines.into_iter().map(|line| line.fit(width)));
    }
    retained.finish()
}

fn render_notification(message: &NotifyMessage, width: u16, row_budget: usize) -> BlockRender {
    let text = message.message.trim();
    if text.is_empty() {
        return retain_block_tail(Vec::new(), row_budget);
    }

    let (prefix, color) = message.appearance();
    render_text(prefix, text, width, color, row_budget)
}

fn render_output(
    entry: &TranscriptBlock,
    output: &str,
    expanded: bool,
    width: u16,
    expansion_key_hint: Option<&str>,
    row_budget: usize,
) -> BlockRender {
    let mut retained = TailBuffer::new(row_budget);
    retained.extend_title(render_output_header(entry, width, expanded));
    if entry.output_gap && (!output.is_empty() || entry.output_notice.is_some()) {
        retained.push(block_separator(width));
    }
    if output.is_empty() {
        return retained.finish();
    }
    let indent = block_indent();
    let detail_prefix = entry.detail_prefix.as_deref().unwrap_or_default();
    let prefix = format!("{indent}{detail_prefix}");
    let (output, label) = match &entry.output_preview {
        OutputPreview::Excerpt(Some((end, label))) if !expanded => {
            (output.get(..*end).unwrap_or(output), Some(label))
        }
        OutputPreview::Excerpt(_) => (output, None),
        _ => (output.trim_end(), None),
    };
    if output.is_empty() && label.is_none() {
        retained.extend(
            wrap(&format!("{prefix}done"), width as usize)
                .into_iter()
                .map(|line| StyledLine::new(line, ThemeColor::Dim).fit(width)),
        );
        return retained.finish();
    }
    // Expand tabs before wrapping and padding: terminal tab stops can make a
    // fitted row wrap again, shifting the viewport and exposing stale rows.
    let output = if output.contains('\t') {
        Cow::Owned(output.replace('\t', "    "))
    } else {
        Cow::Borrowed(output)
    };
    let prefix_width = display_width(&prefix);
    let continuation = " ".repeat(prefix_width);
    let content_width = (width as usize).saturating_sub(prefix_width).max(1);
    let retain_rows = expanded || matches!(entry.output_preview, OutputPreview::Excerpt(_));
    let (rows, total_rows) = if retain_rows {
        wrap_tail(&output, content_width, row_budget.max(1))
    } else if matches!(entry.body, BlockBody::OutputSections(_)) {
        (
            Vec::new(),
            output
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count(),
        )
    } else if entry.output_preview == OutputPreview::Tail {
        wrap_tail(&output, content_width, OUTPUT_COLLAPSE_ROWS)
    } else {
        let (rows, total) = wrap_head(&output, content_width, OUTPUT_COLLAPSE_ROWS - 1);
        if total > rows.len() {
            (Vec::new(), total)
        } else {
            (rows, total)
        }
    };
    let omitted_rows = total_rows.saturating_sub(rows.len());
    if retain_rows {
        retained.omit_rows(omitted_rows);
    } else {
        retained.extend(render_disclosure_summary(
            entry.detail_prefix.as_deref(),
            entry.disclosure_summary,
            &indent,
            omitted_rows,
            expansion_key_hint,
            width,
        ));
    }
    retained.extend(rows.into_iter().enumerate().map(|(index, line)| {
        let indent = if omitted_rows == 0 && index == 0 {
            &prefix
        } else {
            &continuation
        };
        StyledLine::new(line, ThemeColor::Dim)
            .prepend_segment(indent, ThemeColor::Dim)
            .fit(width)
    }));
    if let Some(label) = label {
        let summary = format!("{label}{}", expansion_hint(false, expansion_key_hint));
        retained.extend(wrap(&summary, content_width).into_iter().map(|line| {
            StyledLine::new(line, ThemeColor::Dim)
                .prepend_segment(continuation.as_str(), ThemeColor::Dim)
                .fit(width)
        }));
    }
    retained.finish()
}

fn render_output_sections(sections: &[OutputSection], expanded: bool) -> String {
    let mut output = String::new();
    for section in sections {
        if expanded
            && let Some(preview_chars) = section.preview_chars
            && let Some((end, _)) = section.text.char_indices().nth(preview_chars)
        {
            output.push_str(section.text[..end].trim_end());
            output.push_str(" ...");
            let text = section.text.trim();
            if text.starts_with('{') && text.ends_with('}') {
                output.push('}');
            }
            output.push('\n');
        } else {
            output.push_str(&section.text);
        }
    }
    output
}

fn render_group(
    entry: &TranscriptBlock,
    output: &str,
    expanded: bool,
    width: u16,
    key_hint: Option<&str>,
    row_budget: usize,
) -> BlockRender {
    if expanded {
        return render_output(entry, output, true, width, key_hint, row_budget);
    }
    let mut header = entry.clone();
    header.title_suffix.push(StyledSegment::new(
        expansion_hint(false, key_hint),
        ThemeColor::Dim,
    ));
    let mut retained = TailBuffer::new(row_budget);
    retained.extend_title(render_output_header(&header, width, false));
    retained.finish()
}

fn render_log(text: &str, width: u16, row_budget: usize) -> BlockRender {
    let mut retained = TailBuffer::new(row_budget);
    for source in text.trim_end().lines() {
        let color = log_color(source);
        retained.extend(
            wrap(source, width as usize)
                .into_iter()
                .map(|line| StyledLine::new(line, color).fit(width)),
        );
    }
    retained.finish()
}

fn log_color(line: &str) -> ThemeColor {
    match line.trim_start().split_once(' ').map(|(level, _)| level) {
        Some("WARN") => ThemeColor::Warning,
        Some("ERROR") => ThemeColor::Error,
        _ => ThemeColor::Dim,
    }
}

fn render_diff(
    entry: &TranscriptBlock,
    diff: &DiffView,
    expanded: bool,
    width: u16,
    row_budget: usize,
) -> BlockRender {
    let mut retained = TailBuffer::new(row_budget);
    retained.extend_title(render_output_header(entry, width, expanded));
    if expanded && !diff.is_empty() {
        retained.push(StyledLine::new(String::new(), ThemeColor::Default).fit(width));
        let indent = block_indent();
        let diff_width = (width as usize)
            .saturating_sub(display_width(&indent))
            .max(8) as u16;
        let (lines, total_rows) = render_diff_tail(diff, diff_width, row_budget);
        retained.omit_rows(total_rows.saturating_sub(lines.len()));
        retained.extend(lines.into_iter().map(|line| {
            line.prepend_segment(indent.as_str(), ThemeColor::Dim)
                .fit(width)
        }));
    }
    retained.finish()
}

fn render_thinking(
    entry: &TranscriptBlock,
    text: &str,
    expanded: bool,
    width: u16,
    expansion_key_hint: Option<&str>,
    row_budget: usize,
) -> BlockRender {
    let mut retained = TailBuffer::new(row_budget);
    let hint = if entry.is_collapsible() {
        expansion_hint(expanded, expansion_key_hint)
    } else {
        String::new()
    };
    let title = if entry.status == BlockStatus::Running {
        StyledLine::segments([
            (String::from("∴"), ThemeColor::Running),
            (format!(" Thinking…{hint}"), ThemeColor::Dim),
        ])
        .fit(width)
    } else {
        StyledLine::new(format!("∴ Thinking{hint}"), ThemeColor::Dim).fit(width)
    };
    retained.extend_title([title]);
    if expanded && !text.trim().is_empty() {
        let body_width = block_body_width(width);
        let markdown = render_markdown_tail(text.trim(), body_width, ThemeColor::Dim, row_budget);
        retained.omit_rows(markdown.omitted_rows);
        let prefix = block_indent();
        retained.extend(markdown.lines.into_iter().map(|line| {
            line.prepend_segment(prefix.as_str(), ThemeColor::Dim)
                .fit(width)
        }));
    }
    retained.finish()
}

const INPUT_PREVIEW_ROWS: usize = 5;
const OUTPUT_COLLAPSE_ROWS: usize = 5;

fn render_output_header(entry: &TranscriptBlock, width: u16, expanded: bool) -> Vec<StyledLine> {
    let indent = block_indent();
    let body_width = block_body_width(width) as usize;
    let dot_color = status_color(entry.status);
    let header = match entry.input.as_deref().filter(|input| !input.is_empty()) {
        Some(input) => format!("{} {input}", entry.title),
        None => entry.title.clone(),
    };
    let input_start = entry.title.len() + 1;
    let mut region = entry.input_link.as_ref().and_then(|link| {
        entry.input.as_ref()?.get(link.range.clone())?;
        Some(input_start + link.range.start..input_start + link.range.end)
    });
    let link_uri = entry.input_link.as_ref().map(|link| &link.uri);
    let max_rows = if !expanded && entry.is_collapsible() && entry.input.is_some() {
        INPUT_PREVIEW_ROWS
    } else {
        usize::MAX
    };
    let (mut title_lines, total) = wrap_head_slices(&header, body_width, max_rows);
    let omitted_rows = total.saturating_sub(title_lines.len());
    let mut source = header.as_str();
    let preview;
    let closing = match entry.input.as_deref() {
        Some(input) if input.starts_with('[') && input.ends_with(']') => "]",
        Some(input) if input.starts_with('{') && input.ends_with('}') => "}",
        _ => "",
    };
    if omitted_rows > 0 {
        if let Some(span) = region.take() {
            let mut offset = 0;
            for line in &title_lines {
                if let Some(hit) = region_in_line(source, line, &span) {
                    let projected = region.get_or_insert(offset + hit.start..offset + hit.end);
                    projected.end = offset + hit.end;
                }
                offset += line.len() + 1;
            }
        }
        let visible = title_lines.join("\n");
        let visible = visible.trim_end();
        if let Some(span) = &mut region {
            span.end = span.end.min(visible.len());
        }
        preview = format!("{visible} … {omitted_rows} more lines{closing}");
        source = &preview;
        title_lines = wrap_head_slices(source, body_width, usize::MAX).0;
    }
    let annotation_start = (omitted_rows > 0).then(|| {
        title_lines
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, line)| line.rfind('…').map(|offset| (index, offset)))
            .expect("truncated input has an omission marker")
    });
    let suffix = match entry.title_suffix.as_slice() {
        [] => std::borrow::Cow::Borrowed(""),
        [segment] => std::borrow::Cow::Borrowed(segment.text()),
        segments => std::borrow::Cow::Owned(segments.iter().map(StyledSegment::text).collect()),
    };
    let append_suffix = !suffix.is_empty()
        && title_lines.last().is_some_and(|line| {
            display_width(line).saturating_add(display_width(&suffix)) <= body_width
        });
    let last_index = title_lines.len().saturating_sub(1);
    let mut lines = Vec::new();

    for (index, line) in title_lines.drain(..).enumerate() {
        let dim_offset = annotation_start
            .and_then(|(start_line, offset)| {
                if index == start_line {
                    Some(offset)
                } else if index > start_line {
                    Some(0)
                } else {
                    None
                }
            })
            .unwrap_or(line.len());
        let dim_end =
            if annotation_start.is_some() && index == last_index && line.ends_with(closing) {
                line.len() - closing.len()
            } else {
                line.len()
            };
        let mut segments = Vec::new();
        let mut title_start = 0;
        if let Some(hit) = region
            .as_ref()
            .and_then(|span| region_in_line(source, line, span))
        {
            segments.push(StyledSegment::new(&line[..hit.start], ThemeColor::Title));
            title_start = hit.end;
            segments.push(
                StyledSegment::new(&line[hit], ThemeColor::Title).with_link_uri(link_uri.cloned()),
            );
        }
        segments.push(StyledSegment::new(
            &line[title_start..dim_offset],
            ThemeColor::Title,
        ));
        segments.push(StyledSegment::new(
            &line[dim_offset..dim_end],
            ThemeColor::Dim,
        ));
        segments.push(StyledSegment::new(&line[dim_end..], ThemeColor::Title));
        if append_suffix && index == last_index {
            segments.extend(entry.title_suffix.iter().cloned());
        }
        let title = StyledLine::rich_segments(segments);
        let rendered = if index == 0 {
            title.prepend_styled_segment(BLOCK_PREFIX, dot_color, false, false, false)
        } else {
            title.prepend_segment(indent.as_str(), ThemeColor::Title)
        };
        lines.push(rendered.fit(width));
    }
    if !append_suffix && !suffix.is_empty() {
        lines.extend(
            wrap_head_slices(suffix.trim_start(), body_width, usize::MAX)
                .0
                .into_iter()
                .map(|line| {
                    let mut offset = 0;
                    let segments = entry.title_suffix.iter().filter_map(|segment| {
                        let end = offset + segment.text().len();
                        let region = region_in_line(&suffix, line, &(offset..end));
                        offset = end;
                        region.map(|range| segment.clone().with_text(&line[range]))
                    });
                    StyledLine::rich_segments(segments)
                        .prepend_segment(indent.as_str(), ThemeColor::Title)
                        .fit(width)
                }),
        );
    }
    lines
}

fn region_in_line(source: &str, line: &str, span: &Range<usize>) -> Option<Range<usize>> {
    // Wrapped lines are borrowed slices of the same source.
    let offset = line.as_ptr() as usize - source.as_ptr() as usize;
    let start = span.start.saturating_sub(offset);
    let end = span.end.saturating_sub(offset).min(line.len());
    (start < end).then_some(start..end)
}

fn status_color(status: BlockStatus) -> ThemeColor {
    match status {
        BlockStatus::Success => ThemeColor::Success,
        BlockStatus::Error => ThemeColor::Error,
        BlockStatus::Running => ThemeColor::Running,
        BlockStatus::Idle => ThemeColor::Dim,
    }
}

fn render_disclosure_summary(
    detail_prefix: Option<&str>,
    formatter: Option<fn(usize, Option<&str>) -> StyledSegment>,
    indent: &str,
    hidden_rows: usize,
    key_hint: Option<&str>,
    width: u16,
) -> impl Iterator<Item = StyledLine> {
    formatter
        .filter(|_| hidden_rows > 0)
        .into_iter()
        .flat_map(move |format| {
            let summary = format(hidden_rows, key_hint);
            let detail_prefix = detail_prefix.unwrap_or_default();
            let text = format!("{indent}{detail_prefix}{}", summary.text());
            wrap(&text, width as usize).into_iter().map(move |line| {
                StyledLine::rich_segments([summary.clone().with_text(&line)]).fit(width)
            })
        })
}

fn expansion_hint(expanded: bool, key_hint: Option<&str>) -> String {
    let action = if expanded { "collapse" } else { "expand" };
    key_hint.map_or_else(
        || format!(" ({action})"),
        |key| format!(" ({key} to {action})"),
    )
}

#[cfg(test)]
mod tests {
    use super::super::{line_texts, transcript_item};
    use super::*;
    use crate::{BlockExpansion, NotifyKind};

    #[test]
    fn running_status_uses_running_color() {
        for theme in [crate::Theme::dark(), crate::Theme::light()] {
            assert_eq!(
                theme.color(status_color(BlockStatus::Running)),
                theme.color(ThemeColor::Warning)
            );
        }
    }

    #[test]
    fn error_notification_respects_label_visibility() {
        let notice = NotifyMessage::new(NotifyKind::Error, " \nRequest   failed\n ");
        for (notice, expected) in [
            (notice.clone(), "Error: Request   failed"),
            (notice.without_label(), "Request   failed"),
        ] {
            let rendered = render_notification(&notice, 80, usize::MAX);
            let [line] = rendered.lines.as_slice() else {
                panic!("expected one notification line");
            };
            assert_eq!(line.text.trim_end(), expected);
            assert_eq!(line.fg, ThemeColor::Error);
        }
    }

    fn test_disclosure(rows: usize, key: Option<&str>) -> StyledSegment {
        let key = key.unwrap_or("enter");
        StyledSegment::new(
            format!("Hidden: {rows} ({key} to open)"),
            ThemeColor::Accent,
        )
        .with_bold(true)
    }

    #[test]
    fn user_text_previews_five_rows() {
        let rows = ['a', 'b', 'c', 'd', 'e', 'f'].map(|ch| ch.to_string().repeat(38));
        let mut block = TranscriptBlock::collapsible_text(rows.join(" "));
        let render = |block: &TranscriptBlock, width| {
            render_block(
                TranscriptBlockView {
                    role: BlockRole::User,
                    ..transcript_item(1, block)
                },
                width,
                Some("ctrl+o"),
                usize::MAX,
            )
        };

        assert!(block.set_expanded(false));
        let collapsed = render(&block, 40);
        let expected = rows[..5]
            .iter()
            .enumerate()
            .map(|(index, row)| format!("{}{row}", if index == 0 { "> " } else { "  " }))
            .collect::<Vec<_>>();
        assert_eq!(line_texts(&collapsed.lines[..5]), expected);
        assert_eq!(collapsed.lines.len(), 5);
        block = block
            .with_detail_prefix("→ ")
            .with_disclosure_summary(test_disclosure);
        assert_eq!(
            render(&block, 40).lines[5].text.trim_end(),
            "  → Hidden: 1 (ctrl+o to open)"
        );
        let narrow = render(&block, 20);
        let summary = &narrow.lines[5..];
        assert!(summary.len() > 1);
        assert!(summary.iter().all(|line| {
            let content = &line.segments[0];
            content.color() == ThemeColor::Accent && content.is_bold()
        }));
        let text = summary
            .iter()
            .map(|line| line.text.trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.starts_with("→ Hidden: "));
        assert!(text.ends_with("(ctrl+o to open)"));

        assert!(block.set_expanded(true));
        let expanded = render(&block, 40);
        assert_eq!(line_texts(&expanded.lines[..5]), expected);
        assert_eq!(expanded.lines.len(), 6);
        assert_eq!(expanded.lines[5].text.trim_end(), format!("  {}", rows[5]));
    }

    #[test]
    fn block_rendering_respects_row_budget() {
        let assistant = render_assistant(
            "```text\none\ntwo\nthree\nfour\nfive\n```",
            40,
            PartFlow::Start,
            3,
        );
        assert!(assistant.lines.len() <= 3);
        assert!(assistant.omitted_rows > 0);

        let mut output = TranscriptBlock::output("tool");
        output.set_expanded(true);
        let output_text = (0..1_000)
            .map(|index| format!("output {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let rendered = render_output(&output, &output_text, true, 40, None, 5);
        assert!(rendered.omitted_rows > 0);
        assert_eq!(rendered.lines.len(), 5);

        let diff_text = (0..1_000)
            .map(|index| format!("+line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let diff = DiffView::from_prefixed_text(&diff_text);
        let rendered = render_diff(&output, &diff, true, 40, 5);
        assert!(rendered.omitted_rows > 0);
        assert_eq!(rendered.lines.len(), 5);
    }

    #[test]
    fn input_link_survives_wrapping_and_preview() {
        let path = "中文/".repeat(28);
        let mut entry = TranscriptBlock::output("Read");
        entry.input = Some(format!("[{path}:209-239]"));
        entry.input_link = Some(crate::InputLink {
            range: 1..1 + path.len(),
            uri: "file:///example".into(),
        });
        for expanded in [false, true] {
            for width in [12, 20, 40, 80] {
                let rows = render_output_header(&entry, width, expanded);
                let mut continued = false;
                for (row, line) in rows.iter().enumerate() {
                    let text = line.text.trim_end();
                    let mut column = 0;
                    for ch in text.chars() {
                        let ch_width = display_width(ch.encode_utf8(&mut [0; 4]));
                        for cell in column..column + ch_width {
                            if matches!(ch, '中' | '文' | '/') {
                                assert_eq!(line.link_at_column(cell), Some("file:///example"));
                                continued |= row > 0;
                            } else if !ch.is_whitespace() {
                                assert_eq!(line.link_at_column(cell), None, "{text:?} at {cell}");
                            }
                        }
                        column += ch_width;
                    }
                    assert_eq!(line.link_at_column(column), None);
                }
                assert!(continued);
            }
        }
    }

    #[test]
    fn styled_suffix_keeps_colors_when_wrapped() {
        let mut entry = TranscriptBlock::output("Tool");
        entry.input = Some("[long input]".into());
        entry.title_suffix = vec![
            StyledSegment::new(" · ", ThemeColor::Dim),
            StyledSegment::new("[]", ThemeColor::Warning),
            StyledSegment::new(" 工作 · running", ThemeColor::Dim),
        ];

        for width in [12, 80] {
            let rows = render_output_header(&entry, width, true);
            let segments = rows.iter().flat_map(|row| &row.segments);
            assert_eq!(
                segments
                    .clone()
                    .filter(|segment| segment.color() == ThemeColor::Warning)
                    .map(StyledSegment::text)
                    .collect::<String>(),
                "[]"
            );
            assert!(segments.clone().any(
                |segment| segment.color() == ThemeColor::Dim && segment.text().contains("工作")
            ));
            assert!(
                rows.iter()
                    .all(|row| display_width(&row.text) == usize::from(width))
            );
            assert_eq!(rows.len() == 1, width == 80);
        }
    }

    #[test]
    fn split_input_preserves_layout_and_survives_result_changes() {
        let mut entry = TranscriptBlock::output("Tool");
        entry.input = Some("  first\n第二行 long input".into());
        let header = render_output_header(&entry, 16, true);
        let mut legacy = TranscriptBlock::output("Tool   first\n第二行 long input");
        for suffix in [
            Vec::new(),
            vec![StyledSegment::new(" (timeout 20s)", ThemeColor::Dim)],
        ] {
            let mut split = entry.clone();
            split.title_suffix = suffix.clone();
            legacy.title_suffix = suffix;
            for width in [4, 8, 16, 32, 80] {
                assert_eq!(
                    render_output_header(&split, width, true),
                    render_output_header(&legacy, width, true)
                );
            }
        }
        assert!(header.iter().all(|line| display_width(&line.text) <= 16));
        let diff = DiffView::from_prefixed_text("+result");
        for expanded in [false, true] {
            let output = render_output(&entry, "result", expanded, 16, None, usize::MAX);
            assert_eq!(&output.lines[..header.len()], header.as_slice());
            let output = render_diff(&entry, &diff, expanded, 16, usize::MAX);
            assert_eq!(&output.lines[..header.len()], header.as_slice());
        }
        let bounded = render_output(&entry, "result", true, 16, None, 2);
        assert_eq!(bounded.lines.len(), 2);
        assert!(bounded.omitted_rows > 0);
    }

    #[test]
    fn long_input_shares_expansion_with_output_even_before_output_arrives() {
        let mut entry =
            TranscriptBlock::output("Codemode").with_disclosure_summary(test_disclosure);
        let input = format!("[{}return value;]", "const value = '第二行';\n".repeat(12));
        entry.input = Some(input.clone());
        for width in [16, 40, 80] {
            for output in ["", "script\nresult\nwith\nfive\nlines"] {
                let collapsed =
                    render_output(&entry, output, false, width, Some("ctrl+o"), usize::MAX);
                let header = render_output_header(&entry, width, false);
                assert_eq!(&collapsed.lines[..header.len()], header.as_slice());
                let text = line_texts(&collapsed.lines).join("\n");
                let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(compact.contains(" more lines]"));
                assert!(!text.contains("input rows"));
                let mut annotation_seen = false;
                for segment in header.iter().flat_map(|line| &line.segments) {
                    annotation_seen |= segment.text().contains('…');
                    if annotation_seen && !segment.text().trim().is_empty() {
                        if segment.text() == "]" {
                            assert_eq!(segment.color(), ThemeColor::Title);
                        } else {
                            assert!(!segment.text().contains(']'));
                            assert_eq!(segment.color(), ThemeColor::Dim);
                        }
                    }
                }
                assert!(annotation_seen);
                assert_eq!(
                    text.matches("ctrl+o").count(),
                    usize::from(!output.is_empty())
                );
                assert!(header.iter().any(|line| line.text.contains("第二行'; …")) || width == 16);
                assert!(!text.contains("return value;"));
                let expanded =
                    render_output(&entry, output, true, width, Some("ctrl+o"), usize::MAX);
                let text = line_texts(&expanded.lines).join("\n");
                let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(compact.contains("return value;"));
                assert!(!text.contains("more lines"));
                assert!(
                    expanded
                        .lines
                        .iter()
                        .all(|line| display_width(&line.text) <= width as usize)
                );
                assert_eq!(entry.input.as_deref(), Some(input.as_str()));
            }
        }
    }

    #[test]
    fn output_sections_bound_unicode_previews_without_changing_collapsed_source() {
        for text in [
            "a".repeat(100),
            "a".repeat(101),
            "界".repeat(101),
            "line\n".repeat(100),
            format!("{{\"result\":\"{}\"}}\n", "content ".repeat(100)),
        ] {
            let sections = vec![
                OutputSection {
                    text: "==> text 1/1 <==\n".into(),
                    preview_chars: None,
                },
                OutputSection {
                    text: text.clone().into(),
                    preview_chars: Some(100),
                },
                OutputSection {
                    text: "\n[Full output: /tmp/output.txt]".into(),
                    preview_chars: None,
                },
            ];
            let original = format!("==> text 1/1 <==\n{text}\n[Full output: /tmp/output.txt]");
            assert_eq!(render_output_sections(&sections, false), original);
            let expanded = render_output_sections(&sections, true);
            let expected = if text.chars().count() > 100 {
                let closing = if text.trim().starts_with('{') && text.trim().ends_with('}') {
                    "}"
                } else {
                    ""
                };
                format!(
                    "{} ...{closing}\n",
                    text.chars().take(100).collect::<String>().trim_end()
                )
            } else {
                text
            };
            assert_eq!(
                expanded,
                format!("==> text 1/1 <==\n{expected}\n[Full output: /tmp/output.txt]")
            );
        }
    }

    #[test]
    fn collapsed_tool_output_uses_wrapped_rows() {
        let entry = TranscriptBlock::output("Read")
            .with_detail_prefix("-> ")
            .with_disclosure_summary(test_disclosure);
        let output = "界".repeat(30);
        for (width, expected) in [(22, 4), (18, 5), (16, 6)] {
            let rendered = render_output(&entry, &output, false, width, None, usize::MAX);
            if expected < OUTPUT_COLLAPSE_ROWS {
                let expanded = render_output(&entry, &output, true, width, None, usize::MAX);
                assert_eq!(rendered.lines, expanded.lines);
                assert_eq!(rendered.lines.len(), 1 + expected);
            } else {
                let text = line_texts(&rendered.lines).join(" ");
                assert!(text.contains(&format!("Hidden: {expected}")));
                assert!(!text.contains('界'));
            }
        }
    }

    #[test]
    fn collapsed_tail_output_keeps_last_five_wrapped_rows() {
        let output = format!("{}{}", "界".repeat(30), "終".repeat(5));
        let mut entry = TranscriptBlock::output("Command")
            .with_detail_prefix("-> ")
            .with_disclosure_summary(test_disclosure);
        entry.output_preview = OutputPreview::Tail;
        for (width, expected) in [(26, 4), (20, 5), (16, 7)] {
            let expanded = render_output(&entry, &output, true, width, None, usize::MAX);
            let collapsed = render_output(&entry, &output, false, width, None, usize::MAX);
            let result_rows = &expanded.lines[1..];
            assert_eq!(result_rows.len(), expected);
            if expected <= 5 {
                assert_eq!(collapsed.lines, expanded.lines);
            } else {
                assert_eq!(collapsed.omitted_rows, 0);
                let (header, preview) = collapsed.lines.split_at(collapsed.lines.len() - 5);
                let hidden = expected - 5;
                assert!(
                    line_texts(header)
                        .join(" ")
                        .contains(&format!("Hidden: {hidden}"))
                );
                assert_eq!(preview, &result_rows[expected - 5..]);
            }
        }
    }

    #[test]
    fn tool_output_expands_tabs_before_wrapping() {
        let mut entry = TranscriptBlock::output("Bash");
        entry.output_preview = OutputPreview::Tail;
        let output = "line\n".repeat(6) + "9\t10\tphi-interactive/src/commands.rs";
        let expanded_tabs = output.replace('\t', "    ");
        for width in [24, 80] {
            for expanded in [false, true] {
                let actual = render_output(&entry, &output, expanded, width, None, usize::MAX);
                let expected =
                    render_output(&entry, &expanded_tabs, expanded, width, None, usize::MAX);
                assert_eq!(actual.lines, expected.lines);
                assert_eq!(actual.omitted_rows, expected.omitted_rows);
            }
        }
    }

    #[test]
    fn collapsed_tool_input_shows_five_wrapped_rows() {
        let mut entry = TranscriptBlock::output("Read");
        entry.input = Some("one\ntwo\nthree\nfour\nfive\nsix".into());
        let text = line_texts(&render_output_header(&entry, 40, false)).join("\n");
        assert!(text.contains("five … 1 more lines"));
        assert!(!text.contains("six"));
    }

    #[test]
    fn output_excerpt_keeps_expected_tail() {
        let excerpt = "第一行\r\nsecond\r\nthird";
        let output = format!("{excerpt}\r\nlast");
        let mut entry = TranscriptBlock::output("Example");
        entry.output_preview =
            OutputPreview::Excerpt(Some((excerpt.len(), "… 1 more line".into())));
        for gap in [false, true] {
            entry.output_gap = gap;
            for (expanded, last_row) in [(false, "   … 1 more line (expand)"), (true, "   last")]
            {
                let full = render_output(&entry, &output, expanded, 40, None, 10);
                let rows: Vec<_> = line_texts(&full.lines[1..])
                    .into_iter()
                    .map(str::trim_end)
                    .collect();
                let expected = ["", "   第一行", "   second", "   third", last_row];
                assert_eq!(rows, expected[usize::from(!gap)..]);
                assert_eq!(full.omitted_rows, 0);
                for budget in 1..full.lines.len() {
                    let tail = render_output(&entry, &output, expanded, 40, None, budget);
                    let omitted = full.lines.len() - budget;
                    assert_eq!(tail.lines, full.lines[omitted..]);
                    assert_eq!(tail.omitted_rows, omitted);
                }
            }
        }
        let empty = render_output(&entry, "", false, 40, None, 10);
        assert_eq!(empty.lines.len(), 1);
    }

    #[test]
    fn expanded_tool_output_keeps_wrapped_json_and_unicode_indented() {
        let entry = TranscriptBlock::output("Agent").with_detail_prefix("輸出 ");
        let output = format!("{{\"taskId\":\"{}\"}}\n第二行", "x".repeat(100));
        let lines = render_output(&entry, &output, true, 32, None, usize::MAX).lines;
        let prefix = "   輸出 ";
        assert!(lines[1].text.starts_with(prefix));
        let continuation = " ".repeat(display_width(prefix));
        assert!(
            lines
                .iter()
                .skip(2)
                .all(|line| line.text.starts_with(&continuation))
        );
        assert!(lines.iter().all(|line| display_width(&line.text) <= 32));
        let reconstructed = lines
            .iter()
            .skip(1)
            .enumerate()
            .map(|(index, line)| {
                let indent = if index == 0 { prefix } else { &continuation };
                line.text.trim_end().strip_prefix(indent).unwrap()
            })
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(reconstructed, output.replace('\n', ""));
    }

    #[test]
    fn warning_logs_wrap_without_truncation_and_keep_warning_color() {
        let text = "WARN mcp: deepwiki discovery failed: Unexpected response type";
        let lines = render_log(text, 32, usize::MAX).lines;
        let rendered = lines
            .iter()
            .map(|line| line.text.trim_end())
            .collect::<Vec<_>>()
            .join(" ");

        assert_eq!(rendered, text);
        assert!(lines.iter().all(|line| line.fg == ThemeColor::Warning));
    }

    #[test]
    fn transcript_composition_puts_one_blank_row_between_every_block() {
        let user = TranscriptBlock::text("user");
        let thinking = TranscriptBlock {
            title: String::new(),
            title_suffix: Vec::new(),
            input: None,
            input_link: None,
            body: BlockBody::Thinking("reasoning".into()),
            output_notice: None,
            footer: None,
            expansion: BlockExpansion::Collapsed,
            output_preview: OutputPreview::Summary,
            detail_prefix: None,
            disclosure_summary: None,
            output_gap: false,
            status: BlockStatus::Success,
            indent: 0,
        };
        let mut output = TranscriptBlock::output("Read");
        output.input = Some("{README.md}".into());
        output.body = BlockBody::Output("result".into());
        output.footer = Some(StyledLine::new("   Took 1.2s", ThemeColor::Dim));
        let blocks = [user, thinking, output];
        let roles = [BlockRole::User, BlockRole::Event, BlockRole::Event];
        let lines = render_transcript(
            blocks
                .iter()
                .zip(roles)
                .enumerate()
                .map(|(index, (block, role))| TranscriptBlockView {
                    id: index as u64,
                    layout_revision: 0,
                    content_epoch: 0,
                    role,
                    starts_group: true,
                    block,
                }),
            60,
            Some("ctrl+o"),
        );

        assert_eq!(
            line_texts(&lines),
            [
                "> user",
                "",
                "∴ Thinking (ctrl+o to expand)",
                "",
                "⏺  Read {README.md}",
                "   result",
                "   Took 1.2s",
            ]
        );
    }
}

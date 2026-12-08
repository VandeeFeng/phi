use std::ops::Range;

use unicode_segmentation::GraphemeCursor;

use crate::render::text::wrap_tail_slices;
use crate::{StyledLine, ThemeColor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Equal,
    Insert,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffLine {
    Change {
        kind: DiffLineKind,
        old_line: Option<usize>,
        new_line: Option<usize>,
        text: String,
        /// Sorted, disjoint byte ranges on grapheme boundaries in the unformatted text.
        highlights: Vec<Range<usize>>,
    },
    Omitted,
    Prefixed {
        color: ThemeColor,
        text: String,
    },
}

impl DiffLine {
    pub fn change(
        kind: DiffLineKind,
        old_line: Option<usize>,
        new_line: Option<usize>,
        text: impl Into<String>,
    ) -> Self {
        Self::Change {
            kind,
            old_line,
            new_line,
            text: text.into(),
            highlights: Vec::new(),
        }
    }

    pub fn omitted() -> Self {
        Self::Omitted
    }

    fn prefixed(color: ThemeColor, text: impl Into<String>) -> Self {
        Self::Prefixed {
            color,
            text: text.into(),
        }
    }

    fn line_numbers(&self) -> [Option<usize>; 2] {
        match self {
            Self::Change {
                old_line, new_line, ..
            } => [*old_line, *new_line],
            Self::Omitted | Self::Prefixed { .. } => [None, None],
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffView {
    pub lines: Vec<DiffLine>,
}

impl DiffView {
    pub fn from_prefixed_text(text: &str) -> Self {
        let lines = text
            .lines()
            .map(|line| {
                let kind = match line.as_bytes().first() {
                    Some(b'+') => DiffLineKind::Insert,
                    Some(b'-') => DiffLineKind::Delete,
                    _ => DiffLineKind::Equal,
                };
                DiffLine::prefixed(line_color(kind), line)
            })
            .collect();
        Self { lines }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

pub fn render_diff(diff: &DiffView, width: u16) -> Vec<StyledLine> {
    render_diff_tail(diff, width, usize::MAX).0
}

pub(crate) fn render_diff_tail(
    diff: &DiffView,
    width: u16,
    max_rows: usize,
) -> (Vec<StyledLine>, usize) {
    let line_width = diff
        .lines
        .iter()
        .flat_map(DiffLine::line_numbers)
        .flatten()
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    let mut retained = Vec::new();
    let mut total_rows = 0;
    for line in diff.lines.iter().rev() {
        let (text, color, highlights) = format_diff_line(line, line_width);
        let remaining_rows = max_rows.saturating_sub(retained.len());
        let (lines, rows) = wrap_tail_slices(&text, width as usize, remaining_rows);
        total_rows += rows;
        retained.extend(lines.into_iter().rev().map(|row| {
            // Wrapped rows are slices of the formatted text.
            let start = row.as_ptr() as usize - text.as_ptr() as usize;
            let end = start + row.len();
            let highlight_start = highlights.partition_point(|span| span.end <= start);
            let highlight_end = highlights.partition_point(|span| span.start < end);
            let spans = highlights[highlight_start..highlight_end]
                .iter()
                .map(|span| span.start.saturating_sub(start)..(span.end.min(end) - start))
                .filter(|span| !span.is_empty());
            StyledLine::with_highlights(row, color, spans).fit(width)
        }));
    }
    retained.reverse();
    (retained, total_rows)
}

fn format_diff_line(line: &DiffLine, line_width: usize) -> (String, ThemeColor, Vec<Range<usize>>) {
    let (mut formatted, color, text, highlights) = match line {
        DiffLine::Change {
            kind,
            old_line,
            new_line,
            text,
            highlights,
        } => {
            let (prefix, number) = match kind {
                DiffLineKind::Equal => (' ', old_line.or(*new_line)),
                DiffLineKind::Insert => ('+', *new_line),
                DiffLineKind::Delete => ('-', *old_line),
            };
            (
                format!("{prefix}{:>line_width$} ", number.unwrap_or_default()),
                line_color(*kind),
                text.as_str(),
                highlights.as_slice(),
            )
        }
        DiffLine::Omitted => (
            format!(" {:>line_width$} ", ""),
            ThemeColor::Dim,
            "...",
            &[][..],
        ),
        DiffLine::Prefixed { color, text } => (String::new(), *color, text.as_str(), &[][..]),
    };
    let mut spans = Vec::new();
    let mut offset = 0;
    for span in highlights {
        if span.start < offset || span.is_empty() {
            continue;
        }
        let Some((plain, changed)) = text.get(offset..span.start).zip(text.get(span.clone()))
        else {
            continue;
        };
        append_expanded(&mut formatted, plain);
        let start = formatted.len();
        append_expanded(&mut formatted, changed);
        spans.push(start..formatted.len());
        offset = span.end;
    }
    append_expanded(&mut formatted, &text[offset..]);
    // The gutter and expanded tabs can change grapheme boundaries.
    let is_boundary = |offset| {
        GraphemeCursor::new(offset, formatted.len(), true).is_boundary(&formatted, 0) == Ok(true)
    };
    spans.retain(|span| is_boundary(span.start) && is_boundary(span.end));
    (formatted, color, spans)
}

fn line_color(kind: DiffLineKind) -> ThemeColor {
    match kind {
        DiffLineKind::Insert => ThemeColor::Success,
        DiffLineKind::Delete => ThemeColor::Error,
        DiffLineKind::Equal => ThemeColor::Dim,
    }
}

fn append_expanded(out: &mut String, text: &str) {
    let mut parts = text.split('\t');
    out.push_str(parts.next().unwrap_or_default());
    for part in parts {
        out.push_str("   ");
        out.push_str(part);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_long_diff_lines_without_losing_content() {
        for text in [
            "document-content-".repeat(20),
            "文档内容完整显示".repeat(20),
            "👩‍💻🇨🇳e\u{301}".repeat(20),
        ] {
            let diff = DiffView {
                lines: vec![
                    DiffLine::change(DiffLineKind::Delete, Some(12), None, "old"),
                    DiffLine::change(DiffLineKind::Insert, None, Some(12), &text),
                ],
            };
            for width in [8, 20, 80] {
                let lines = render_diff(&diff, width);
                let actual = lines
                    .iter()
                    .map(|line| line.text.trim_end())
                    .collect::<String>();
                assert_eq!(actual, format!("-12 old+12 {text}"));
                assert!(
                    lines.iter().all(
                        |line| crate::render::text::display_width(&line.text) <= width as usize
                    )
                );
                for budget in [0, 1, 2, usize::MAX] {
                    let (tail, total) = render_diff_tail(&diff, width, budget);
                    assert_eq!(total, lines.len());
                    assert_eq!(tail, lines[lines.len().saturating_sub(budget)..]);
                }
            }
        }
    }

    #[test]
    fn reverse_video_follows_changed_text_across_wraps() {
        let diff = DiffView {
            lines: vec![DiffLine::Change {
                kind: DiffLineKind::Insert,
                old_line: None,
                new_line: Some(1),
                text: "\t中中中中中中中中 end".into(),
                highlights: std::iter::once(1..25).collect(),
            }],
        };
        for width in [6, 8, 40] {
            let rows = render_diff(&diff, width);
            let mut expected = render_diff(
                &DiffView::from_prefixed_text("+1 \t中中中中中中中中 end"),
                width,
            );
            for row in &mut expected {
                if let (Some(start), Some(end)) = (row.text.find('中'), row.text.rfind('中')) {
                    let start = crate::text::display_width(&row.text[..start]);
                    let end = crate::text::display_width(&row.text[..end + '中'.len_utf8()]);
                    row.reverse_columns(start..end);
                    *row = row.clone().fit(width);
                }
            }
            assert_eq!(
                rows.iter().map(|row| &row.text).collect::<Vec<_>>(),
                expected.iter().map(|row| &row.text).collect::<Vec<_>>()
            );
            for (row, expected) in rows.iter().zip(expected) {
                // Selection can include the line's padding in its plain segment.
                let segments = |row: &StyledLine| {
                    row.segments
                        .iter()
                        .filter(|part| !part.text().trim().is_empty())
                        .cloned()
                        .map(|part| {
                            let text = part.text().trim_end().to_owned();
                            part.with_text(&text)
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(segments(row), segments(&expected));
            }
            assert_eq!(render_diff_tail(&diff, width, 1).0, rows[rows.len() - 1..]);
        }
    }

    #[test]
    fn ignores_highlights_that_split_a_grapheme() {
        let text = "\u{1100}\u{1161}!";
        let diff = DiffView {
            lines: vec![DiffLine::Change {
                kind: DiffLineKind::Insert,
                old_line: None,
                new_line: Some(1),
                text: text.into(),
                highlights: std::iter::once(0..'\u{1100}'.len_utf8()).collect(),
            }],
        };
        let plain = DiffView::from_prefixed_text(&format!("+1 {text}"));
        assert_eq!(render_diff(&diff, 6), render_diff(&plain, 6));
    }

    #[test]
    fn renders_semantic_and_prefixed_diff_lines() {
        let semantic = DiffView {
            lines: vec![
                DiffLine::change(DiffLineKind::Delete, Some(2), None, "b"),
                DiffLine::change(DiffLineKind::Insert, None, Some(2), "B"),
            ],
        };
        let semantic_lines = render_diff(&semantic, 80);
        assert_eq!(semantic_lines[0].text.trim_end(), "-2 b");
        assert_eq!(semantic_lines[1].text.trim_end(), "+2 B");

        let prefixed = DiffView::from_prefixed_text("-2 old\n+2 new");
        let prefixed_lines = render_diff(&prefixed, 80);
        assert_eq!(prefixed_lines[0].text.trim_end(), "-2 old");
        assert_eq!(prefixed_lines[1].text.trim_end(), "+2 new");
    }
}

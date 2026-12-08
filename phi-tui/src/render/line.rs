use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

use crate::text::{display_width, fit, truncate};
use crate::{TerminalImage, ThemeColor};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledSegment {
    text: String,
    fg: ThemeColor,
    bg: Option<ThemeColor>,
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    reversed: bool,
    // URI preserves non-web targets such as mailto: and file:.
    link_uri: Option<String>,
}

impl StyledSegment {
    pub fn new(text: impl Into<String>, fg: ThemeColor) -> Self {
        Self {
            text: text.into(),
            fg,
            bg: None,
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            reversed: false,
            link_uri: None,
        }
    }

    pub(super) fn with_background(mut self, bg: Option<ThemeColor>) -> Self {
        self.bg = bg;
        self
    }

    pub(super) fn background(&self) -> Option<ThemeColor> {
        self.bg
    }

    pub(super) fn reversed(mut self) -> Self {
        self.reversed = true;
        self
    }

    pub(super) fn is_reversed(&self) -> bool {
        self.reversed
    }

    pub fn with_bold(mut self, bold: bool) -> Self {
        self.bold = bold;
        self
    }

    pub fn with_italic(mut self, italic: bool) -> Self {
        self.italic = italic;
        self
    }

    pub fn with_underline(mut self, underline: bool) -> Self {
        self.underline = underline;
        self
    }

    pub fn with_strikethrough(mut self, strikethrough: bool) -> Self {
        self.strikethrough = strikethrough;
        self
    }

    #[inline]
    pub fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn with_text(mut self, text: &str) -> Self {
        if self.text != text {
            self.text.clear();
            self.text.push_str(text);
        }
        self
    }

    pub(crate) fn heap_capacity(&self) -> usize {
        self.text.capacity()
            + self
                .link_uri
                .as_ref()
                .map_or(0, |link_uri| link_uri.capacity())
    }

    #[inline]
    pub fn color(&self) -> ThemeColor {
        self.fg
    }

    #[inline]
    pub fn is_bold(&self) -> bool {
        self.bold
    }

    #[inline]
    pub fn is_italic(&self) -> bool {
        self.italic
    }

    #[inline]
    pub fn is_underlined(&self) -> bool {
        self.underline
    }

    #[inline]
    pub fn is_strikethrough(&self) -> bool {
        self.strikethrough
    }

    pub(crate) fn with_link_uri(mut self, link_uri: Option<String>) -> Self {
        self.link_uri = link_uri;
        self
    }

    #[inline]
    pub(crate) fn link_uri(&self) -> Option<&str> {
        self.link_uri.as_deref()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledLine {
    pub text: String,
    pub fg: ThemeColor,
    pub bold: bool,
    pub bg: Option<ThemeColor>,
    pub segments: Vec<StyledSegment>,
    pub image: Option<TerminalImage>,
    pub(crate) image_owner: Option<u32>,
    pub(super) image_size: Option<super::image::ImageCellSize>,
}

impl StyledLine {
    pub fn new(text: impl Into<String>, fg: ThemeColor) -> Self {
        Self {
            text: text.into(),
            fg,
            bold: false,
            bg: None,
            segments: Vec::new(),
            image: None,
            image_owner: None,
            image_size: None,
        }
    }

    pub fn image(image: TerminalImage) -> Self {
        Self {
            image: Some(image),
            ..Self::new(String::new(), ThemeColor::Default)
        }
    }

    pub fn segments(segments: impl IntoIterator<Item = (impl Into<String>, ThemeColor)>) -> Self {
        Self::rich_segments(
            segments
                .into_iter()
                .map(|(text, fg)| StyledSegment::new(text, fg)),
        )
    }

    pub fn rich_segments(segments: impl IntoIterator<Item = StyledSegment>) -> Self {
        let segments = segments.into_iter().collect::<Vec<_>>();
        let text = segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect();
        Self {
            text,
            fg: ThemeColor::Default,
            bold: false,
            bg: None,
            segments,
            image: None,
            image_owner: None,
            image_size: None,
        }
    }

    /// Apply reverse video to sorted, disjoint byte ranges within a row.
    pub(crate) fn with_highlights(
        text: &str,
        color: ThemeColor,
        highlights: impl Iterator<Item = Range<usize>>,
    ) -> Self {
        let mut highlights = highlights.peekable();
        if highlights.peek().is_none() {
            return Self::new(text, color);
        }
        let mut segments = Vec::new();
        push_reversed_spans(
            &mut segments,
            text,
            &StyledSegment::new("", color),
            highlights,
        );
        Self::rich_segments(segments)
    }

    /// Link destination at a terminal display column, if any.
    pub(crate) fn link_at_column(&self, column: usize) -> Option<&str> {
        let mut start = 0;
        for segment in &self.segments {
            let end = start + display_width(segment.text());
            if (start..end).contains(&column) {
                return segment.link_uri();
            }
            start = end;
        }
        None
    }

    pub fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub fn bg(mut self, bg: ThemeColor) -> Self {
        self.bg = Some(bg);
        self
    }

    /// Reverse the graphemes touched by a display-column range, excluding trailing padding.
    pub(crate) fn reverse_columns(&mut self, columns: Range<usize>) {
        if columns.is_empty() || self.image.is_some() || self.image_owner.is_some() {
            return;
        }
        let rendered;
        let text = if self.segments.is_empty() {
            &self.text
        } else {
            rendered = self.segments.iter().map(StyledSegment::text).collect();
            &rendered
        };
        let mut selected = None::<Range<usize>>;
        let mut column = 0;
        for (offset, grapheme) in text.trim_end().grapheme_indices(true) {
            let end = column + display_width(grapheme);
            if column >= columns.end {
                break;
            }
            if end > columns.start {
                selected.get_or_insert(offset..offset).end = offset + grapheme.len();
            }
            column = end;
        }
        let Some(selected) = selected else { return };
        if self.segments.is_empty() {
            self.segments = vec![StyledSegment::new(&self.text, self.fg).with_bold(self.bold)];
        }
        let mut offset = 0;
        for segment in std::mem::take(&mut self.segments) {
            let length = segment.text.len();
            let start = selected.start.saturating_sub(offset).min(length);
            let end = selected.end.saturating_sub(offset).min(length);
            offset += length;
            if start == end {
                self.segments.push(segment);
                continue;
            }
            let mut style = segment;
            let text = std::mem::take(&mut style.text);
            push_reversed_spans(
                &mut self.segments,
                &text,
                &style,
                std::iter::once(start..end),
            );
        }
    }

    pub fn prepend_segment(self, text: impl Into<String>, fg: ThemeColor) -> Self {
        self.prepend_styled_segment(text, fg, false, false, false)
    }

    pub fn prepend_styled_segment(
        mut self,
        text: impl Into<String>,
        fg: ThemeColor,
        bold: bool,
        italic: bool,
        underline: bool,
    ) -> Self {
        let prefix_text = text.into();
        let original_text = self.text.clone();
        self.text = format!("{prefix_text}{original_text}");
        let prefix = StyledSegment::new(prefix_text, fg)
            .with_bold(bold)
            .with_italic(italic)
            .with_underline(underline);
        if self.segments.is_empty() {
            self.segments = vec![
                prefix,
                StyledSegment::new(original_text, self.fg).with_bold(self.bold),
            ];
        } else {
            self.segments.insert(0, prefix);
        }
        self
    }

    pub fn fit(mut self, width: u16) -> Self {
        self.fit_mut(width);
        self
    }

    pub fn fit_mut(&mut self, width: u16) {
        let width = width as usize;
        self.text = if self.image.is_some() {
            truncate(&self.text, width)
        } else {
            fit(&self.text, width)
        };
        if self.segments.is_empty() {
            return;
        }

        let mut used = 0;
        let mut fitted = Vec::new();
        for mut segment in std::mem::take(&mut self.segments) {
            if used >= width {
                break;
            }
            segment.text = truncate(&segment.text, width - used);
            used += display_width(&segment.text);
            if !segment.text.is_empty() {
                fitted.push(segment);
            }
        }
        if used < width && self.image.is_none() {
            fitted.push(StyledSegment::new(
                " ".repeat(width - used),
                ThemeColor::Default,
            ));
        }
        self.segments = fitted;
    }
}

fn push_reversed_spans(
    segments: &mut Vec<StyledSegment>,
    text: &str,
    style: &StyledSegment,
    spans: impl Iterator<Item = Range<usize>>,
) {
    let mut offset = 0;
    for span in spans {
        if offset < span.start {
            segments.push(style.clone().with_text(&text[offset..span.start]));
        }
        segments.push(style.clone().with_text(&text[span.clone()]).reversed());
        offset = span.end;
    }
    if offset < text.len() {
        segments.push(style.clone().with_text(&text[offset..]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_columns_preserves_graphemes_styles_and_padding() {
        let uri = "https://example.com";
        let mut line = StyledLine::rich_segments([
            StyledSegment::new("a中e\u{301}", ThemeColor::Accent)
                .with_bold(true)
                .with_background(Some(ThemeColor::MdCodeBlock))
                .with_link_uri(Some(uri.into())),
            StyledSegment::new("!   ", ThemeColor::Dim),
        ]);
        line.reverse_columns(2..10);
        assert_eq!(line.text, "a中e\u{301}!   ");
        assert_eq!(
            line.segments
                .iter()
                .map(|segment| (segment.text(), segment.is_reversed()))
                .collect::<Vec<_>>(),
            [
                ("a", false),
                ("中e\u{301}", true),
                ("!", true),
                ("   ", false)
            ]
        );
        assert_eq!(line.segments[1].color(), ThemeColor::Accent);
        assert_eq!(line.segments[1].background(), Some(ThemeColor::MdCodeBlock));
        assert_eq!(line.segments[1].link_uri(), Some(uri));
        assert!(line.segments[1].is_bold());
        assert_eq!(line.link_at_column(2), Some(uri));
    }

    #[test]
    fn selection_preserves_overlapping_diff_highlights() {
        let mut line = StyledLine::with_highlights(
            "a中bcde   ",
            ThemeColor::Success,
            [1..4, 6..7].into_iter(),
        );
        line.reverse_columns(2..5);

        assert_eq!(line.text, "a中bcde   ");
        assert_eq!(
            line.segments
                .iter()
                .map(|segment| (segment.text(), segment.is_reversed()))
                .collect::<Vec<_>>(),
            [
                ("a", false),
                ("中", true),
                ("bc", true),
                ("d", true),
                ("e   ", false)
            ]
        );
    }

    #[test]
    fn fit_truncates_styled_segments() {
        let line =
            StyledLine::segments([("ab", ThemeColor::Accent), ("cde", ThemeColor::Dim)]).fit(4);

        assert_eq!(line.text, "abcd");
        assert_eq!(line.segments[0].text, "ab");
        assert_eq!(line.segments[1].text, "cd");
    }
}

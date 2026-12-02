use unicode_segmentation::UnicodeSegmentation;

use crate::{ImageProtocol, StyledLine, StyledSegment, ThemeColor};

use super::Cursor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overlay<'a> {
    pub row: usize,
    pub col: u16,
    pub lines: &'a [StyledLine],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayAnchor {
    Center,
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
    LeftCenter,
    RightCenter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlaySize {
    Cells(u16),
    Percent(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OverlayMargin {
    pub top: usize,
    pub right: u16,
    pub bottom: usize,
    pub left: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayOptions {
    pub width: Option<OverlaySize>,
    pub min_width: u16,
    pub max_width: Option<u16>,
    pub max_height: Option<OverlaySize>,
    pub anchor: OverlayAnchor,
    pub row: Option<OverlaySize>,
    pub col: Option<OverlaySize>,
    pub offset_x: i16,
    pub offset_y: isize,
    pub margin: OverlayMargin,
}

impl Default for OverlayOptions {
    fn default() -> Self {
        Self {
            width: None,
            min_width: 1,
            max_width: None,
            max_height: None,
            anchor: OverlayAnchor::Center,
            row: None,
            col: None,
            offset_x: 0,
            offset_y: 0,
            margin: OverlayMargin::default(),
        }
    }
}

impl OverlayOptions {
    pub fn centered_panel() -> Self {
        Self {
            width: Some(OverlaySize::Percent(100)),
            min_width: 32,
            max_width: Some(72),
            margin: OverlayMargin::horizontal(4),
            anchor: OverlayAnchor::Center,
            ..Self::default()
        }
    }

    pub fn upper_centered_panel() -> Self {
        Self {
            row: Some(OverlaySize::Percent(33)),
            ..Self::centered_panel()
        }
    }
}

impl OverlayMargin {
    pub fn all(value: u16) -> Self {
        Self {
            top: value as usize,
            right: value,
            bottom: value as usize,
            left: value,
        }
    }

    pub fn horizontal(value: u16) -> Self {
        Self {
            left: value,
            right: value,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayFrame {
    pub row: usize,
    pub col: u16,
    pub width: u16,
    pub max_height: Option<usize>,
}

impl OverlayFrame {
    pub fn as_overlay<'a>(&self, lines: &'a [StyledLine]) -> Overlay<'a> {
        Overlay {
            row: self.row,
            col: self.col,
            lines,
        }
    }
}

pub fn resolve_overlay_frame(
    options: OverlayOptions,
    term_width: u16,
    term_height: usize,
    content_height: usize,
) -> OverlayFrame {
    let margin_left = options.margin.left.min(term_width);
    let margin_right = options
        .margin
        .right
        .min(term_width.saturating_sub(margin_left));
    let margin_top = options.margin.top.min(term_height);
    let margin_bottom = options
        .margin
        .bottom
        .min(term_height.saturating_sub(margin_top));
    let available_width = term_width.saturating_sub(margin_left + margin_right).max(1);
    let available_height = term_height
        .saturating_sub(margin_top + margin_bottom)
        .max(1);
    let mut width = options
        .width
        .map(|size| resolve_width(size, term_width))
        .unwrap_or(available_width.min(80));
    width = width.max(options.min_width);
    if let Some(max_width) = options.max_width {
        width = width.min(max_width);
    }
    width = width.min(term_width).max(1);
    let max_height = options
        .max_height
        .map(|size| resolve_height(size, term_height).min(available_height));
    let height = max_height.map_or(content_height, |max| content_height.min(max));
    let row = resolve_overlay_row(options, height, term_height, available_height, margin_top);
    let col = resolve_overlay_col(options, width, term_width, available_width, margin_left);
    OverlayFrame {
        row,
        col,
        width,
        max_height,
    }
}

fn resolve_width(size: OverlaySize, term_width: u16) -> u16 {
    match size {
        OverlaySize::Cells(value) => value,
        OverlaySize::Percent(percent) => term_width.saturating_mul(percent.min(100)) / 100,
    }
}

fn resolve_height(size: OverlaySize, term_height: usize) -> usize {
    match size {
        OverlaySize::Cells(value) => value as usize,
        OverlaySize::Percent(percent) => {
            term_height.saturating_mul(percent.min(100) as usize) / 100
        }
    }
}

fn resolve_overlay_row(
    options: OverlayOptions,
    height: usize,
    term_height: usize,
    available_height: usize,
    margin_top: usize,
) -> usize {
    let ignore_vertical_margins = height > available_height;
    let min_row = if ignore_vertical_margins {
        0
    } else {
        margin_top
    };
    let max_row = if ignore_vertical_margins {
        term_height.saturating_sub(height)
    } else {
        term_height
            .saturating_sub(options.margin.bottom)
            .saturating_sub(height)
    };
    let base = if let Some(row) = options.row {
        match row {
            OverlaySize::Cells(value) => value as usize,
            OverlaySize::Percent(percent) => {
                margin_top
                    + available_height.saturating_sub(height) * percent.min(100) as usize / 100
            }
        }
    } else {
        match options.anchor {
            OverlayAnchor::TopLeft | OverlayAnchor::TopCenter | OverlayAnchor::TopRight => {
                margin_top
            }
            OverlayAnchor::BottomLeft
            | OverlayAnchor::BottomCenter
            | OverlayAnchor::BottomRight => margin_top + available_height.saturating_sub(height),
            OverlayAnchor::LeftCenter | OverlayAnchor::Center | OverlayAnchor::RightCenter => {
                margin_top + available_height.saturating_sub(height) / 2
            }
        }
    };
    apply_offset(base, options.offset_y, min_row, max_row)
}

fn resolve_overlay_col(
    options: OverlayOptions,
    width: u16,
    term_width: u16,
    available_width: u16,
    margin_left: u16,
) -> u16 {
    let ignore_horizontal_margins = width > available_width;
    let min_col = if ignore_horizontal_margins {
        0
    } else {
        margin_left
    };
    let max_col = if ignore_horizontal_margins {
        term_width.saturating_sub(width)
    } else {
        term_width
            .saturating_sub(options.margin.right)
            .saturating_sub(width)
    };
    let base = if let Some(col) = options.col {
        match col {
            OverlaySize::Cells(value) => value,
            OverlaySize::Percent(percent) => {
                margin_left + available_width.saturating_sub(width) * percent.min(100) / 100
            }
        }
    } else {
        match options.anchor {
            OverlayAnchor::TopLeft | OverlayAnchor::LeftCenter | OverlayAnchor::BottomLeft => {
                margin_left
            }
            OverlayAnchor::TopRight | OverlayAnchor::RightCenter | OverlayAnchor::BottomRight => {
                margin_left + available_width.saturating_sub(width)
            }
            OverlayAnchor::TopCenter | OverlayAnchor::Center | OverlayAnchor::BottomCenter => {
                margin_left + available_width.saturating_sub(width) / 2
            }
        }
    };
    apply_offset(
        base as usize,
        options.offset_x as isize,
        min_col as usize,
        max_col as usize,
    ) as u16
}

fn apply_offset(value: usize, offset: isize, min: usize, max: usize) -> usize {
    value
        .saturating_add_signed(offset)
        .clamp(min.min(max), max.max(min))
}

#[cfg(test)]
pub(super) fn prepare_image_lines(
    lines: &[StyledLine],
    width: u16,
    protocol: Option<ImageProtocol>,
    cursor: Cursor,
) -> (Vec<StyledLine>, Cursor) {
    let (lines, cursor, _) =
        prepare_owned_image_lines(lines.to_vec(), width, protocol, None, cursor);
    (lines, cursor)
}

pub(super) fn prepare_owned_image_lines(
    lines: Vec<StyledLine>,
    width: u16,
    protocol: Option<ImageProtocol>,
    cell_pixels: Option<(f64, f64)>,
    mut cursor: Cursor,
) -> (Vec<StyledLine>, Cursor, Vec<usize>) {
    let mut rendered = Vec::new();
    let mut logical_row_heights = Vec::new();
    for (index, mut source) in lines.into_iter().enumerate() {
        let Some(image) = &source.image else {
            rendered.push(source);
            logical_row_heights.push(1);
            continue;
        };
        let prefix_width = crate::text::display_width(&source.text) as u16;
        if protocol.is_none() || prefix_width >= width {
            let fallback = image.fallback();
            source.image = None;
            source.image_size = None;
            source.segments.clear();
            source.text.push_str(&fallback);
            rendered.push(source.fit(width));
            logical_row_heights.push(1);
            continue;
        }
        let size = image.cell_size(width - prefix_width, protocol, cell_pixels);
        let image_id = image.id();
        source.image_size = Some(size);
        rendered.push(source);
        logical_row_heights.push(size.rows as usize);
        rendered.extend((1..size.rows).map(|_| {
            let mut line = StyledLine::new(String::new(), ThemeColor::Default).fit(width);
            line.image_owner = Some(image_id);
            line
        }));
        if index < cursor.row {
            cursor.row = cursor
                .row
                .saturating_add(size.rows.saturating_sub(1) as usize);
        }
    }
    (rendered, cursor, logical_row_heights)
}

pub(super) fn logical_rows_before(logical_row_heights: &[usize], painted_rows: usize) -> usize {
    let mut consumed = 0;
    logical_row_heights
        .iter()
        .take_while(|span| {
            if consumed + **span > painted_rows {
                return false;
            }
            consumed += **span;
            true
        })
        .count()
}

pub(super) fn compose_owned_overlays(
    mut rendered: Vec<StyledLine>,
    overlays: &[Overlay<'_>],
    width: u16,
    height: usize,
) -> Vec<StyledLine> {
    let min_lines_needed = overlays
        .iter()
        .map(|overlay| overlay.row + overlay.lines.len())
        .max()
        .unwrap_or(0);
    let working_height = rendered.len().max(height).max(min_lines_needed);
    rendered.resize_with(working_height, || {
        StyledLine::new(String::new(), ThemeColor::Default).fit(width)
    });
    let viewport_top = working_height.saturating_sub(height);
    for overlay in overlays {
        for (index, line) in overlay.lines.iter().enumerate() {
            let row = viewport_top + overlay.row + index;
            if row >= rendered.len() {
                continue;
            }
            rendered[row] =
                overlay_line(&rendered[row], line, overlay.col as usize, width as usize);
        }
    }
    rendered
}

#[cfg(test)]
mod overlay_style_tests {
    use super::*;

    #[test]
    fn overlay_slices_unicode_by_display_columns() {
        let base = StyledLine::new("界e\u{301}界tail", ThemeColor::Running);
        let overlay = StyledLine::new("X", ThemeColor::Text);
        for (column, expected) in [
            (0, "X e\u{301}界tail"),
            (1, " Xe\u{301}界tail"),
            (2, "界X界tail"),
            (3, "界e\u{301}X tail"),
            (4, "界e\u{301} Xtail"),
        ] {
            let composed = overlay_line(&base, &overlay, column, 9);
            assert_eq!(composed.text, expected);
            assert_eq!(crate::text::display_width(&composed.text), 9);
        }
    }

    #[test]
    fn overlay_preserves_running_dot_color() {
        let base = StyledLine::rich_segments([
            StyledSegment::new("⏺  ", ThemeColor::Running),
            StyledSegment::new("[agent] probe", ThemeColor::Title),
        ]);
        let overlay = StyledLine::new("panel", ThemeColor::Text);
        let composed = overlay_line(&base, &overlay, 5, 24);
        assert_eq!(composed.segments[0], base.segments[0]);
    }
}

fn overlay_line(base: &StyledLine, overlay: &StyledLine, col: usize, width: usize) -> StyledLine {
    if base.image.is_some() || base.image_owner.is_some() {
        return base.clone();
    }
    let col = col.min(width);
    let overlay_width = crate::text::display_width(&overlay.text).min(width - col);
    let overlay = overlay.clone().fit(overlay_width as u16);
    let suffix_start = col + crate::text::display_width(&overlay.text);
    let mut segments = slice_line_segments(base, 0, col);
    segments.extend(slice_line_segments(&overlay, 0, suffix_start - col));
    segments.extend(slice_line_segments(base, suffix_start, width));
    let mut line = StyledLine::rich_segments(segments);
    line.bg = overlay.bg;
    line.fit(width as u16)
}

fn slice_line_segments(line: &StyledLine, start: usize, end: usize) -> Vec<StyledSegment> {
    let fallback;
    let segments = if line.segments.is_empty() {
        fallback = [StyledSegment::new(&line.text, line.fg).with_bold(line.bold)];
        &fallback[..]
    } else {
        &line.segments[..]
    };
    let mut column = 0;
    let mut sliced = Vec::new();
    for segment in segments {
        let mut text = String::new();
        for grapheme in segment.text().graphemes(true) {
            let next_column = column + crate::text::display_width(grapheme);
            if column >= start && next_column <= end {
                text.push_str(grapheme);
            } else if column < end && next_column > start {
                // A partially covered wide grapheme cannot be painted intact.
                text.push_str(&" ".repeat(next_column.min(end) - column.max(start)));
            }
            column = next_column;
        }
        if !text.is_empty() {
            let slice = StyledSegment::new(text, segment.color())
                .with_background(segment.background())
                .with_bold(segment.is_bold())
                .with_italic(segment.is_italic())
                .with_underline(segment.is_underlined())
                .with_strikethrough(segment.is_strikethrough())
                .with_link_uri(segment.link_uri().map(str::to_owned));
            sliced.push(if segment.is_reversed() {
                slice.reversed()
            } else {
                slice
            });
        }
        if column >= end {
            break;
        }
    }
    if column < end {
        sliced.push(StyledSegment::new(
            " ".repeat(end - column.max(start)),
            line.fg,
        ));
    }
    sliced
}

#[cfg(test)]
mod image_layout_tests {
    use super::super::image_line;
    use super::*;

    #[test]
    fn supported_images_reserve_rows_and_translate_cursor() {
        let lines = vec![image_line(), StyledLine::new("editor", ThemeColor::Default)];
        let cursor = Cursor { row: 1, col: 0 };

        let (rendered, cursor) =
            prepare_image_lines(&lines, 60, Some(ImageProtocol::Kitty), cursor);

        let rows = lines[0]
            .image
            .as_ref()
            .unwrap()
            .cell_size(60, Some(ImageProtocol::Kitty), None)
            .rows as usize;
        assert_eq!(rendered.len(), rows + 1);
        assert_eq!(cursor.row, rows);
        assert!(rendered[0].image.is_some());
        assert!(
            rendered[1..rows]
                .iter()
                .all(|line| line.image_owner.is_some())
        );
    }

    #[test]
    fn unsupported_images_render_compact_fallbacks() {
        let (rendered, _) =
            prepare_image_lines(&[image_line()], 60, None, Cursor { row: 0, col: 0 });

        assert_eq!(rendered.len(), 1);
        assert!(rendered[0].text.starts_with("[Image: image/png 1x1]"));
        assert!(rendered[0].image.is_none());
    }
}

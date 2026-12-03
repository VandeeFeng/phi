use std::{
    env,
    io::{self, Write},
};

use crossterm::cursor::{Hide, MoveDown, MoveTo, MoveToColumn, Show};
use crossterm::queue;
use crossterm::style::{
    Attribute, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate, size};

use crate::render::image::{
    delete_kitty_image, detect_image_protocol, encode_iterm2, encode_kitty, read_cell_pixels,
};
use crate::terminal::linked_replay_supported;
use crate::{HistorySnapshot, ImageProtocol, StyledLine, Theme, ThemeColor};

mod alternate;
pub(crate) use alternate::AlternateRenderer;
mod frame;
mod paint;

pub use frame::{
    Overlay, OverlayAnchor, OverlayFrame, OverlayMargin, OverlayOptions, OverlaySize,
    resolve_overlay_frame,
};
use frame::{compose_owned_overlays, logical_rows_before, prepare_owned_image_lines};
use paint::{HistoryReplay, delete_kitty_images, move_to_row, render_frame, replace_history_frame};

const OSC8_OPEN_PREFIX: &str = "\x1b]8;;";
const OSC8_CLOSE: &str = "\x1b]8;;\x1b\\";

fn write_line<W: Write>(
    stdout: &mut W,
    line: &StyledLine,
    theme: &Theme,
    image_protocol: Option<ImageProtocol>,
) -> anyhow::Result<()> {
    queue!(
        stdout,
        SetAttribute(Attribute::Reset),
        SetForegroundColor(theme.color(line.fg))
    )?;
    if let Some(bg) = line.bg {
        queue!(stdout, SetBackgroundColor(theme.color(bg)))?;
    }
    if line.bold {
        queue!(stdout, SetAttribute(Attribute::Bold))?;
    }
    if line.segments.is_empty() {
        queue!(stdout, Print(&line.text))?;
    } else {
        for segment in &line.segments {
            queue!(
                stdout,
                SetAttribute(Attribute::Reset),
                SetForegroundColor(theme.color(segment.color()))
            )?;
            if let Some(bg) = segment.background().or(line.bg) {
                queue!(stdout, SetBackgroundColor(theme.color(bg)))?;
            }
            if segment.is_bold() {
                queue!(stdout, SetAttribute(Attribute::Bold))?;
            }
            if segment.is_italic() {
                queue!(stdout, SetAttribute(Attribute::Italic))?;
            }
            if segment.is_underlined() {
                queue!(stdout, SetAttribute(Attribute::Underlined))?;
            }
            if segment.is_strikethrough() {
                queue!(stdout, SetAttribute(Attribute::CrossedOut))?;
            }
            if segment.is_reversed() {
                queue!(stdout, SetAttribute(Attribute::Reverse))?;
            }
            let uri = segment
                .link_uri()
                .filter(|_| crate::terminal::hyperlinks_supported());
            write_segment(stdout, segment.text(), uri)?;
        }
    }
    queue!(stdout, SetAttribute(Attribute::Reset), ResetColor)?;
    if let (Some(image), Some(size), Some(protocol)) =
        (&line.image, line.image_size, image_protocol)
    {
        let sequence = match protocol {
            ImageProtocol::Kitty => encode_kitty(image, size),
            ImageProtocol::Iterm2 => Some(encode_iterm2(image, size)),
        };
        queue!(stdout, Print(sequence.unwrap_or_else(|| image.fallback())))?;
    }
    Ok(())
}

fn write_segment<W: Write>(stdout: &mut W, text: &str, uri: Option<&str>) -> anyhow::Result<()> {
    let uri = uri.filter(|uri| link_uri_safe(uri));
    if let Some(uri) = uri {
        write!(stdout, "{OSC8_OPEN_PREFIX}{uri}\x1b\\")?;
    }
    queue!(stdout, Print(text))?;
    if uri.is_some() {
        write!(stdout, "{OSC8_CLOSE}")?;
    }
    Ok(())
}

fn link_uri_safe(uri: &str) -> bool {
    !uri.is_empty() && !uri.chars().any(char::is_control)
}

const RESET_SCROLL_REGION: &str = "\x1b[r";

const MIN_WIDTH: u16 = 24;
const MAX_RENDER_LINES: usize = 2_000;
const OUTPUT_BUFFER_BYTES: usize = 64 * 1024;

pub(crate) fn append_scrollback(lines: &[StyledLine], theme: &Theme) -> anyhow::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    let (_, rows) = size()?;
    let stdout = io::stdout();
    let mut output = io::BufWriter::with_capacity(OUTPUT_BUFFER_BYTES, stdout.lock());
    write_scrollback_to(&mut output, rows, lines, theme)
}

fn write_scrollback_to(
    output: &mut impl Write,
    rows: u16,
    lines: &[StyledLine],
    theme: &Theme,
) -> anyhow::Result<()> {
    // The primary cursor may be in the middle of its viewport (e.g. in an editor).
    // Start on a new row below all existing content, with full-screen scrolling.
    queue!(
        output,
        Print(RESET_SCROLL_REGION),
        MoveTo(0, rows.saturating_sub(1)),
        Print("\r\n")
    )?;
    for line in lines {
        write_line(output, line, theme, None)?;
        if let Some(image) = &line.image {
            queue!(output, Print(image.fallback()))?;
        }
        queue!(output, Print("\r\n"))?;
    }
    output.flush()?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub row: usize,
    pub col: u16,
}

/// Pending history must not be acknowledged until all output has flushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderProgress {
    Pending,
    Complete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    Synchronous,
    Cooperative,
}

#[derive(Debug, Clone, Default)]
pub struct Frame {
    pub lines: Vec<StyledLine>,
    pub cursor: Option<Cursor>,
    pub logical_origin: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryChange {
    Unchanged,
    Invalidated,
    Discontinuous,
}

#[derive(Debug, Clone, Copy)]
struct PaintContext<'a> {
    width: u16,
    height: usize,
    cursor: Cursor,
    show_cursor: bool,
    theme: &'a Theme,
    image_protocol: Option<ImageProtocol>,
    cell_pixels: Option<(f64, f64)>,
    content_len: usize,
    history: &'a HistorySnapshot,
    history_prefix_rows: usize,
}

#[derive(Debug, Clone)]
pub struct RenderState {
    previous_painted_rows: Vec<StyledLine>,
    previous_history: HistorySnapshot,
    previous_painted_origin: usize,
    previous_logical_origin: usize,
    previous_logical_row_heights: Vec<usize>,
    previous_width: u16,
    previous_height: u16,
    previous_viewport_top: usize,
    hardware_cursor_row: usize,
    max_lines_rendered: usize,
    previous_content_len: usize,
    previous_has_overlays: bool,
    clear_on_shrink: bool,
    linked_replay_supported: bool,
}

impl Default for RenderState {
    fn default() -> Self {
        Self {
            previous_painted_rows: Vec::new(),
            previous_history: HistorySnapshot::default(),
            previous_painted_origin: 0,
            previous_logical_origin: 0,
            previous_logical_row_heights: Vec::new(),
            previous_width: 0,
            previous_height: 0,
            previous_viewport_top: 0,
            hardware_cursor_row: 0,
            max_lines_rendered: 0,
            previous_content_len: 0,
            previous_has_overlays: false,
            clear_on_shrink: env::var("PHI_CLEAR_ON_SHRINK").map_or(false, |value| {
                matches!(value.as_str(), "1" | "true") || !matches!(value.as_str(), "0" | "false")
            }),
            linked_replay_supported: linked_replay_supported(),
        }
    }
}

impl RenderState {
    fn resolve_painted_origin(&self, logical_origin: usize) -> (usize, bool) {
        if self.previous_painted_rows.is_empty() {
            return (logical_origin, false);
        }
        if logical_origin < self.previous_logical_origin {
            return (logical_origin, true);
        }
        let dropped_logical_rows = logical_origin - self.previous_logical_origin;
        if dropped_logical_rows >= self.previous_logical_row_heights.len() {
            return (logical_origin, dropped_logical_rows > 0);
        }
        let dropped_painted_rows = self.previous_logical_row_heights[..dropped_logical_rows]
            .iter()
            .sum::<usize>();
        (
            self.previous_painted_origin
                .saturating_add(dropped_painted_rows),
            false,
        )
    }

    fn align_painted_origin(&mut self, origin: usize) -> bool {
        if self.previous_painted_rows.is_empty() {
            self.previous_painted_origin = origin;
            return false;
        }
        if origin < self.previous_painted_origin {
            return true;
        }
        let dropped = origin - self.previous_painted_origin;
        if dropped == 0 {
            return false;
        }
        if dropped >= self.previous_painted_rows.len() {
            return true;
        }
        self.previous_painted_rows.drain(..dropped);
        self.previous_viewport_top = self.previous_viewport_top.saturating_sub(dropped);
        self.hardware_cursor_row = self.hardware_cursor_row.saturating_sub(dropped);
        self.max_lines_rendered = self.max_lines_rendered.saturating_sub(dropped);
        self.previous_content_len = self.previous_content_len.saturating_sub(dropped);
        self.previous_painted_origin = origin;
        false
    }
}

#[derive(Debug, Clone)]
pub struct TuiRenderer {
    state: RenderState,
    theme: Theme,
    image_protocol: Option<ImageProtocol>,
    cell_pixels: Option<(f64, f64)>,
    history_invalidated: bool,
    history: HistorySnapshot,
    retired_image_ids: Vec<u32>,
    pending_replay: Option<HistoryReplay>,
    recovery_needed: bool,
}

impl TuiRenderer {
    /// Set the retained transcript. Primary frame rows after its tail are transient chrome.
    pub fn set_history(&mut self, history: HistorySnapshot) {
        let current = history
            .image_ids()
            .iter()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        self.retired_image_ids.retain(|id| !current.contains(id));
        self.retired_image_ids.extend(
            self.history
                .image_ids()
                .iter()
                .copied()
                .filter(|id| !current.contains(id)),
        );
        self.history = history;
    }

    pub fn invalidate_history(&mut self) {
        self.history_invalidated = true;
        if self.pending_replay.take().is_some() {
            self.recovery_needed = true;
        }
    }

    pub fn new(theme: Theme) -> Self {
        Self {
            state: RenderState::default(),
            theme,
            image_protocol: detect_image_protocol(),
            cell_pixels: None,
            history_invalidated: false,
            history: HistorySnapshot::default(),
            retired_image_ids: Vec::new(),
            pending_replay: None,
            recovery_needed: false,
        }
    }

    pub fn with_image_protocol(mut self, protocol: Option<ImageProtocol>) -> Self {
        self.image_protocol = protocol;
        self
    }

    pub fn render(&mut self, lines: &[StyledLine], cursor: Option<Cursor>) -> anyhow::Result<()> {
        self.render_with_overlays(lines, &[], cursor)
    }

    pub fn render_with_overlays(
        &mut self,
        lines: &[StyledLine],
        overlays: &[Overlay<'_>],
        cursor: Option<Cursor>,
    ) -> anyhow::Result<()> {
        self.render_materialized_with_overlays(
            Frame {
                lines: lines.to_vec(),
                cursor,
                logical_origin: 0,
            },
            overlays,
        )
    }

    pub(crate) fn render_materialized_with_overlays(
        &mut self,
        frame: Frame,
        overlays: &[Overlay<'_>],
    ) -> anyhow::Result<()> {
        self.render_materialized(frame, overlays, RenderMode::Synchronous)
            .map(|_| ())
    }

    fn paint_frame_step(
        &mut self,
        stdout: &mut impl Write,
        frame: Frame,
        overlays: &[Overlay<'_>],
        width: u16,
        height: usize,
        mode: RenderMode,
    ) -> anyhow::Result<RenderProgress> {
        let result = self.paint_frame(stdout, frame, overlays, width, height, mode);
        if result.is_err() {
            self.recover_paint(stdout);
        }
        result
    }

    fn paint_frame(
        &mut self,
        stdout: &mut impl Write,
        frame: Frame,
        overlays: &[Overlay<'_>],
        width: u16,
        height: usize,
        mode: RenderMode,
    ) -> anyhow::Result<RenderProgress> {
        let Frame {
            lines,
            cursor,
            logical_origin,
        } = frame;
        let show_cursor = cursor.is_some();
        let cursor = cursor.unwrap_or(Cursor {
            row: lines.len().saturating_sub(1),
            col: 0,
        });
        let (image_lines, cursor, mut logical_row_heights) =
            prepare_owned_image_lines(lines, width, self.image_protocol, self.cell_pixels, cursor);
        let painted_line_count = image_lines.len();
        let mut rendered_lines = if overlays.is_empty() {
            image_lines
        } else {
            compose_owned_overlays(image_lines, overlays, width, height)
        };
        logical_row_heights.extend(std::iter::repeat_n(
            1,
            rendered_lines.len().saturating_sub(painted_line_count),
        ));
        let mut trim_start = rendered_lines.len().saturating_sub(MAX_RENDER_LINES);
        while trim_start > 0 && rendered_lines[trim_start].image_owner.is_some() {
            trim_start -= 1;
        }
        let trimmed_logical_rows = logical_rows_before(&logical_row_heights, trim_start);
        let trimmed_painted_rows = logical_row_heights[..trimmed_logical_rows]
            .iter()
            .sum::<usize>();
        logical_row_heights.drain(..trimmed_logical_rows);
        if trim_start > 0 {
            rendered_lines = rendered_lines.split_off(trim_start);
        }
        let cursor = Cursor {
            row: cursor.row.saturating_sub(trim_start),
            col: cursor.col,
        };
        let retained_logical_origin = logical_origin.saturating_add(trimmed_logical_rows);
        let mut candidate = self.state.clone();
        let history_change = if self.history_invalidated {
            HistoryChange::Invalidated
        } else {
            HistoryChange::Unchanged
        };
        let content_len = rendered_lines.len();
        if mode == RenderMode::Synchronous && self.pending_replay.take().is_some() {
            self.recovery_needed = true;
        }
        let paint = PaintContext {
            width,
            height,
            cursor,
            show_cursor,
            theme: &self.theme,
            image_protocol: self.image_protocol,
            cell_pixels: self.cell_pixels,
            content_len,
            history: &self.history,
            history_prefix_rows: retained_logical_origin,
        };
        if let Some(mut replay) = self.pending_replay.take() {
            if replay.accepts(&rendered_lines, paint) {
                let changed_rows = replay.update(rendered_lines, paint, overlays);
                let progress = replay.advance(stdout, &changed_rows, &self.theme)?;
                self.accept_replay(replay, progress);
                return Ok(progress);
            }
            self.recovery_needed = true;
        }
        queue!(stdout, BeginSynchronizedUpdate)?;
        if self.recovery_needed {
            queue!(stdout, Print(RESET_SCROLL_REGION))?;
        }
        if self.image_protocol == Some(ImageProtocol::Kitty) {
            for id in &self.retired_image_ids {
                queue!(stdout, Print(delete_kitty_image(*id)))?;
            }
        }
        let result = if self.recovery_needed {
            candidate.previous_painted_origin = retained_logical_origin;
            candidate.previous_has_overlays = !overlays.is_empty();
            replace_history_frame(stdout, &mut candidate, &rendered_lines, paint, mode)
        } else {
            render_frame(
                stdout,
                &mut candidate,
                &rendered_lines,
                paint,
                !overlays.is_empty(),
                history_change,
                mode,
            )
        };
        queue!(stdout, EndSynchronizedUpdate)?;
        let progress = result?;
        stdout.flush()?;
        candidate.previous_painted_rows = rendered_lines;
        candidate.previous_history = self.history.clone();
        candidate.previous_painted_origin = candidate
            .previous_painted_origin
            .saturating_add(trim_start.saturating_sub(trimmed_painted_rows));
        candidate.previous_logical_origin = retained_logical_origin;
        candidate.previous_logical_row_heights = logical_row_heights;
        if progress == RenderProgress::Pending {
            self.pending_replay = Some(HistoryReplay {
                state: candidate,
                cursor,
                show_cursor,
                next_row: 0,
            });
        } else {
            self.commit_paint(candidate);
        }
        Ok(progress)
    }

    pub(crate) fn render_materialized_step(
        &mut self,
        frame: Frame,
        overlays: &[Overlay<'_>],
    ) -> anyhow::Result<RenderProgress> {
        self.render_materialized(frame, overlays, RenderMode::Cooperative)
    }

    fn update_cell_pixels(&mut self, pixels: (f64, f64)) {
        if self
            .cell_pixels
            .replace(pixels)
            .is_some_and(|old| old != pixels)
            && (!self.state.previous_history.image_ids().is_empty()
                || self
                    .state
                    .previous_painted_rows
                    .iter()
                    .any(|line| line.image_size.is_some()))
        {
            self.invalidate_history();
            self.recovery_needed = true;
        }
    }

    fn render_materialized(
        &mut self,
        frame: Frame,
        overlays: &[Overlay<'_>],
        mut mode: RenderMode,
    ) -> anyhow::Result<RenderProgress> {
        if self.image_protocol.is_some() {
            self.update_cell_pixels(read_cell_pixels());
        }
        let stdout = io::stdout();
        let mut stdout = io::BufWriter::with_capacity(OUTPUT_BUFFER_BYTES, stdout.lock());
        let (width, height) = size()?;
        // Partial regions can discard native history on Windows Terminal.
        if mode == RenderMode::Cooperative
            && (width <= MIN_WIDTH || cfg!(windows) || env::var_os("WT_SESSION").is_some())
        {
            mode = RenderMode::Synchronous;
        }
        self.paint_frame_step(
            &mut stdout,
            frame,
            overlays,
            width.saturating_sub(1).max(MIN_WIDTH),
            height as usize,
            mode,
        )
    }

    pub(crate) fn continue_render(&mut self) -> anyhow::Result<Option<RenderProgress>> {
        let (width, height) = size()?;
        if self.pending_replay.as_ref().is_some_and(|replay| {
            replay.state.previous_width != width.saturating_sub(1).max(MIN_WIDTH)
                || replay.state.previous_height != height
        }) {
            return Ok(None);
        }
        let stdout = io::stdout();
        let mut stdout = io::BufWriter::with_capacity(OUTPUT_BUFFER_BYTES, stdout.lock());
        self.continue_to(&mut stdout).map(Some)
    }

    fn continue_to(&mut self, stdout: &mut impl Write) -> anyhow::Result<RenderProgress> {
        let Some(mut replay) = self.pending_replay.take() else {
            anyhow::bail!("no history replacement is pending");
        };
        match replay.advance(stdout, &[], &self.theme) {
            Ok(progress) => {
                self.accept_replay(replay, progress);
                Ok(progress)
            }
            Err(error) => {
                self.recover_paint(stdout);
                Err(error)
            }
        }
    }

    fn accept_replay(&mut self, replay: HistoryReplay, progress: RenderProgress) {
        if progress == RenderProgress::Complete {
            self.commit_paint(replay.state);
        } else {
            self.pending_replay = Some(replay);
        }
    }

    fn commit_paint(&mut self, state: RenderState) {
        self.state = state;
        self.history_invalidated = false;
        self.recovery_needed = false;
        self.retired_image_ids.clear();
    }

    fn recover_paint(&mut self, stdout: &mut impl Write) {
        self.pending_replay = None;
        self.recovery_needed = true;
        self.history_invalidated = true;
        let _ = queue!(
            stdout,
            Print("\x1b\\"),
            Print(RESET_SCROLL_REGION),
            EndSynchronizedUpdate
        );
        let _ = stdout.flush();
    }

    pub fn clear(&mut self) -> anyhow::Result<()> {
        let mut stdout = io::stdout();
        if self.image_protocol == Some(ImageProtocol::Kitty) {
            for id in self
                .history
                .image_ids()
                .iter()
                .chain(&self.retired_image_ids)
            {
                queue!(stdout, Print(delete_kitty_image(*id)))?;
            }
        }
        delete_kitty_images(
            &mut stdout,
            &self.state.previous_painted_rows,
            self.image_protocol,
        )?;
        queue!(
            stdout,
            Hide,
            Print(RESET_SCROLL_REGION),
            Clear(ClearType::All),
            crossterm::cursor::MoveTo(0, 0),
            Clear(ClearType::Purge)
        )?;
        stdout.flush()?;
        self.pending_replay = None;
        self.recovery_needed = false;
        self.state = RenderState::default();
        self.history_invalidated = false;
        self.history = HistorySnapshot::default();
        self.retired_image_ids.clear();
        Ok(())
    }

    pub(crate) fn park_primary(&mut self) -> anyhow::Result<()> {
        self.park_primary_to(&mut io::stdout().lock())
    }

    fn park_primary_to(&mut self, stdout: &mut impl Write) -> anyhow::Result<()> {
        let state = self
            .pending_replay
            .as_mut()
            .map(|replay| &mut replay.state)
            .unwrap_or(&mut self.state);
        let height = usize::from(state.previous_height);
        let top = state.previous_viewport_top;
        let end = state.previous_painted_rows.len().min(top + height);
        if end <= top {
            return Ok(());
        }
        let transcript_rows = state
            .previous_history
            .rows()
            .saturating_sub(state.previous_logical_origin);
        let transcript_end: usize = state
            .previous_logical_row_heights
            .iter()
            .take(transcript_rows)
            .sum();
        let start = transcript_end.clamp(top, end);
        let mut output = Vec::new();
        queue!(output, BeginSynchronizedUpdate, Hide)?;
        if start < end {
            let chrome = &state.previous_painted_rows[start..end];
            delete_kitty_images(&mut output, chrome, self.image_protocol)?;
            move_to_row(&mut output, state.hardware_cursor_row, top, start, top)?;
            for row in start..end {
                if row > start {
                    queue!(output, MoveDown(1))?;
                }
                queue!(output, Clear(ClearType::CurrentLine))?;
            }
            move_to_row(&mut output, end - 1, top, start, top)?;
            queue!(output, MoveToColumn(0))?;
        } else if state.hardware_cursor_row != end {
            move_to_row(&mut output, state.hardware_cursor_row, top, end - 1, top)?;
            queue!(output, Print("\r\n"))?;
        }
        queue!(output, EndSynchronizedUpdate)?;
        if let Err(error) = stdout.write_all(&output).and_then(|()| stdout.flush()) {
            self.recover_paint(stdout);
            return Err(error.into());
        }
        // Keep the live paint map so returning to primary can diff against what was erased.
        state.previous_painted_rows[start..end]
            .fill(StyledLine::new(String::new(), ThemeColor::Default));
        state.previous_viewport_top = top.max(start.saturating_add(1).saturating_sub(height));
        state.hardware_cursor_row = start;
        Ok(())
    }

    pub fn finish(&mut self) -> anyhow::Result<()> {
        self.finish_to(&mut io::stdout())
    }

    fn finish_to(&mut self, stdout: &mut impl Write) -> anyhow::Result<()> {
        let state = self
            .pending_replay
            .as_ref()
            .map(|replay| &replay.state)
            .unwrap_or(&self.state);
        let mut output = Vec::new();
        if self.recovery_needed {
            // A partial write can leave both margins and the cursor unknown.
            queue!(output, Print(RESET_SCROLL_REGION), EndSynchronizedUpdate)?;
            if state.previous_height > 0 {
                queue!(
                    output,
                    crossterm::cursor::MoveTo(0, state.previous_height - 1),
                    Print("\r\n")
                )?;
            }
        } else if state.previous_painted_rows.is_empty() {
            return Ok(());
        } else {
            // Successful replay batches restore margins before flushing. Keep the cursor anchor.
            let last_row = state.previous_content_len.saturating_sub(1);
            let target_row = if state.previous_height == 0 {
                last_row
            } else {
                (state.previous_viewport_top + usize::from(state.previous_height - 1)).min(last_row)
            };
            move_to_row(
                &mut output,
                state.hardware_cursor_row,
                state.previous_viewport_top,
                target_row,
                state.previous_viewport_top,
            )?;
            queue!(output, MoveToColumn(0), Print("\r\n"))?;
        }
        queue!(output, Show)?;
        if let Err(error) = stdout.write_all(&output).and_then(|()| stdout.flush()) {
            self.pending_replay = None;
            self.recovery_needed = true;
            self.history_invalidated = true;
            return Err(error.into());
        }
        self.pending_replay = None;
        self.recovery_needed = false;
        self.history_invalidated = false;
        self.state = RenderState::default();
        Ok(())
    }
}

impl Default for TuiRenderer {
    fn default() -> Self {
        Self::new(Theme::default())
    }
}

#[cfg(test)]
fn image_line() -> StyledLine {
    let image = crate::TerminalImage::from_base64(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
        "image/png",
    )
    .unwrap();
    StyledLine::image(image)
}

#[cfg(test)]
mod render_state_tests {
    use super::*;

    #[test]
    fn native_scrollback_appends_below_primary_content_without_purging() {
        let mut terminal = vt100::Parser::new(3, 24, 32);
        terminal.process(b"older\r\nfirst\r\neditor\r\nfooter\x1b[2;3H");
        let lines = [
            StyledLine::new("native", ThemeColor::Text),
            StyledLine::new("transcript", ThemeColor::Text),
        ];
        let mut output = Vec::new();
        write_scrollback_to(&mut output, 3, &lines, &Theme::default()).unwrap();
        assert!(!String::from_utf8_lossy(&output).contains("\x1b[3J"));
        terminal.process(&output);
        assert_eq!(terminal.screen().contents(), "native\ntranscript");
        terminal.screen_mut().set_scrollback(usize::MAX);
        assert_eq!(terminal.screen().contents(), "older\nfirst\neditor");
        terminal.screen_mut().set_scrollback(1);
        assert_eq!(terminal.screen().contents(), "footer\nnative\ntranscript");
    }

    #[test]
    fn logical_origin_accounts_for_image_rows_and_rebases_retained_lines() {
        let mut state = RenderState {
            previous_painted_rows: (0..7)
                .map(|index| StyledLine::new(index.to_string(), ThemeColor::Default))
                .collect(),
            previous_painted_origin: 20,
            previous_logical_origin: 10,
            previous_logical_row_heights: vec![5, 1, 1],
            previous_viewport_top: 5,
            hardware_cursor_row: 6,
            max_lines_rendered: 7,
            previous_content_len: 7,
            ..RenderState::default()
        };

        let (painted_origin, discontinuity) = state.resolve_painted_origin(11);
        assert_eq!((painted_origin, discontinuity), (25, false));
        assert!(!state.align_painted_origin(painted_origin));
        assert_eq!(state.previous_painted_origin, 25);
        assert_eq!(state.previous_painted_rows.len(), 2);
        assert_eq!(state.previous_viewport_top, 0);
        assert_eq!(state.hardware_cursor_row, 1);
        assert_eq!(state.max_lines_rendered, 2);
        assert_eq!(state.previous_content_len, 2);
    }

    #[test]
    fn non_overlapping_or_backward_origins_require_redraw() {
        let mut state = RenderState {
            previous_painted_rows: vec![StyledLine::new("line", ThemeColor::Default)],
            previous_painted_origin: 5,
            ..RenderState::default()
        };

        assert!(state.align_painted_origin(4));
        assert!(state.align_painted_origin(6));
        assert_eq!(state.previous_painted_origin, 5);
    }
}

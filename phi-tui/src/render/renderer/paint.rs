use std::io::Write;

use crossterm::cursor::{Hide, MoveDown, MoveToColumn, MoveUp, Show};
use crossterm::queue;
use crossterm::style::Print;
use crossterm::terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate};

use crate::render::image::delete_kitty_image;
use crate::{HistorySnapshot, ImageProtocol, StyledLine, Theme, ThemeColor};

use super::frame::{Overlay, prepare_owned_image_lines};
use super::{
    Cursor, HistoryChange, PaintContext, RESET_SCROLL_REGION, RenderMode, RenderProgress,
    RenderState, link_uri_safe, write_line,
};

const REPLAY_REGION_ROWS: usize = 2;
const REPLAY_BATCH_BYTES: usize = 16 * 1024;
const SET_REPLAY_REGION: &str = "\x1b[1;2r";
const HISTORY_REPLAY_BATCH_ROWS: usize = 64;

pub(super) fn render_frame(
    stdout: &mut impl Write,
    state: &mut RenderState,
    lines: &[StyledLine],
    paint: PaintContext<'_>,
    has_overlays: bool,
    history_change: HistoryChange,
    mode: RenderMode,
) -> anyhow::Result<RenderProgress> {
    if paint.history_prefix_rows > state.previous_logical_origin
        && state.previous_width == paint.width
        && state.previous_height == paint.height as u16
        && history_change != HistoryChange::Discontinuous
        && !has_overlays
        && !state.previous_has_overlays
        && (!state.clear_on_shrink || lines.len() >= state.max_lines_rendered)
        && append_history(stdout, state, lines, paint)?
    {
        return Ok(RenderProgress::Complete);
    }
    let (origin, discontinuity) = state.resolve_painted_origin(paint.history_prefix_rows);
    let history_change = if discontinuity || state.align_painted_origin(origin) {
        HistoryChange::Discontinuous
    } else {
        history_change
    };
    let progress = render_diff(
        stdout,
        state,
        lines,
        paint,
        has_overlays,
        history_change,
        mode,
    )?;
    state.previous_painted_origin = origin;
    state.previous_has_overlays = has_overlays;
    Ok(progress)
}

fn append_history(
    stdout: &mut impl Write,
    state: &mut RenderState,
    lines: &[StyledLine],
    paint: PaintContext<'_>,
) -> anyhow::Result<bool> {
    let shared_rows = shared_history_prefix(
        &state.previous_history,
        paint.history,
        paint.history_prefix_rows,
    );
    if shared_rows < state.previous_logical_origin || shared_rows >= paint.history_prefix_rows {
        return Ok(false);
    }
    let logical_start = shared_rows - state.previous_logical_origin;
    let Some(heights) = state.previous_logical_row_heights.get(..logical_start) else {
        return Ok(false);
    };
    let start = heights.iter().sum::<usize>();
    let prefix_rows = paint.history_prefix_rows - shared_rows;
    if start < state.previous_viewport_top
        || start > state.previous_painted_rows.len()
        || prefix_rows + lines.len() < state.previous_painted_rows.len().saturating_sub(start)
    {
        return Ok(false);
    }
    let append = start == state.previous_painted_rows.len();
    let target = start.saturating_sub(usize::from(append));
    if target < state.previous_viewport_top {
        return Ok(false);
    }
    queue!(stdout, Hide)?;
    delete_kitty_images(
        stdout,
        &state.previous_painted_rows[start..],
        paint.image_protocol,
    )?;
    move_to_row(
        stdout,
        state.hardware_cursor_row,
        state.previous_viewport_top,
        target,
        state.previous_viewport_top,
    )?;
    if append {
        queue!(stdout, Print("\r\n"))?;
    } else {
        queue!(stdout, MoveToColumn(0))?;
    }
    let prefix_height = write_history_range(stdout, paint, shared_rows, paint.history_prefix_rows)?;
    if !lines.is_empty() {
        write_lines(
            stdout,
            lines,
            0,
            lines.len() - 1,
            paint.theme,
            paint.image_protocol,
        )?;
    }
    let advance = start + prefix_height;
    let end = advance + lines.len();
    state.previous_painted_origin = state.previous_painted_origin.saturating_add(advance);
    state.previous_viewport_top = state
        .previous_viewport_top
        .max(end.saturating_sub(paint.height))
        .saturating_sub(advance);
    state.hardware_cursor_row = lines.len().saturating_sub(1);
    state.max_lines_rendered = lines.len();
    state.previous_content_len = paint.content_len;
    position_cursor(stdout, state, paint.cursor, paint.show_cursor)?;
    Ok(true)
}

fn shared_history_prefix(
    previous: &HistorySnapshot,
    current: &HistorySnapshot,
    limit: usize,
) -> usize {
    let mut previous = previous.chunks().iter().map(|chunk| &chunk[..]);
    let mut current = current.chunks().iter().map(|chunk| &chunk[..]);
    let mut old = previous.next().unwrap_or_default();
    let mut new = current.next().unwrap_or_default();
    let mut shared = 0;
    while shared < limit {
        if old.is_empty() {
            let Some(chunk) = previous.next() else { break };
            old = chunk;
            continue;
        }
        if new.is_empty() {
            let Some(chunk) = current.next() else { break };
            new = chunk;
            continue;
        }
        let count = old.len().min(new.len()).min(limit - shared);
        if !std::ptr::eq(old.as_ptr(), new.as_ptr()) {
            if let Some(offset) = old[..count]
                .iter()
                .zip(&new[..count])
                .position(|(a, b)| a != b)
            {
                return shared + offset;
            }
        }
        shared += count;
        old = &old[count..];
        new = &new[count..];
    }
    shared
}

fn render_diff(
    stdout: &mut impl Write,
    state: &mut RenderState,
    lines: &[StyledLine],
    paint: PaintContext<'_>,
    has_overlays: bool,
    history_change: HistoryChange,
    mode: RenderMode,
) -> anyhow::Result<RenderProgress> {
    let PaintContext {
        width,
        height,
        cursor,
        show_cursor,
        theme,
        image_protocol,
        content_len,
        ..
    } = paint;
    if state.previous_width == 0 {
        full_render(stdout, state, lines, paint, false)?;
        return Ok(RenderProgress::Complete);
    }
    let width_changed = state.previous_width != width;
    let height_changed = state.previous_height != height as u16;
    let replace_history = match history_change {
        HistoryChange::Unchanged => false,
        HistoryChange::Invalidated => {
            state.previous_logical_origin > paint.history_prefix_rows
                || history_prefix_changed(
                    &state.previous_history,
                    paint.history,
                    paint.history_prefix_rows,
                )
        }
        HistoryChange::Discontinuous => {
            state.previous_viewport_top > 0
                || state.previous_logical_origin > 0
                || state.previous_painted_origin > 0
                || paint.history_prefix_rows > 0
        }
    };
    if state.previous_painted_rows.is_empty() || width_changed || height_changed || replace_history
    {
        if width_changed || height_changed || replace_history {
            return replace_history_frame(stdout, state, lines, paint, mode);
        }
        full_render(stdout, state, lines, paint, false)?;
        return Ok(RenderProgress::Complete);
    }

    let mut prev_viewport_top = state.previous_viewport_top;
    let mut viewport_top = prev_viewport_top;
    let mut hardware_cursor_row = state.hardware_cursor_row;

    if state.clear_on_shrink && !has_overlays && lines.len() < state.max_lines_rendered {
        return replace_history_frame(stdout, state, lines, paint, mode);
    }

    let (first_changed, last_changed) = changed_range(&state.previous_painted_rows, lines);
    let Some(first_changed) = first_changed else {
        position_cursor(stdout, state, cursor, show_cursor)?;
        state.previous_content_len = content_len;
        state.previous_height = height as u16;
        return Ok(RenderProgress::Complete);
    };
    let last_changed = last_changed.unwrap_or(first_changed);
    let (first_changed, last_changed) = expand_changed_range_for_images(
        &state.previous_painted_rows,
        lines,
        first_changed,
        last_changed,
    );
    let prev_viewport_bottom = prev_viewport_top + height.saturating_sub(1);
    if first_changed < prev_viewport_top {
        return replace_history_frame(stdout, state, lines, paint, mode);
    }

    let appended_lines = lines.len() > state.previous_painted_rows.len();
    let append_start =
        appended_lines && first_changed == state.previous_painted_rows.len() && first_changed > 0;
    let removed_rows = state
        .previous_painted_rows
        .len()
        .saturating_sub(lines.len());
    let move_target = if first_changed >= lines.len() {
        lines.len().saturating_sub(1)
    } else if append_start {
        first_changed - 1
    } else {
        first_changed
    };
    if move_target < prev_viewport_top || removed_rows > height {
        return replace_history_frame(stdout, state, lines, paint, mode);
    }

    queue!(stdout, Hide)?;
    if first_changed < state.previous_painted_rows.len() {
        let end = last_changed.min(state.previous_painted_rows.len() - 1);
        delete_kitty_images(
            stdout,
            &state.previous_painted_rows[first_changed..=end],
            image_protocol,
        )?;
    }
    if move_target > prev_viewport_bottom {
        let current_screen_row = hardware_cursor_row
            .saturating_sub(prev_viewport_top)
            .min(height.saturating_sub(1));
        let move_to_bottom = height.saturating_sub(1).saturating_sub(current_screen_row);
        if move_to_bottom > 0 {
            queue!(stdout, MoveDown(move_to_bottom as u16))?;
        }
        let scroll = move_target - prev_viewport_bottom;
        for _ in 0..scroll {
            queue!(stdout, Print("\r\n"))?;
        }
        prev_viewport_top += scroll;
        viewport_top += scroll;
        hardware_cursor_row = move_target;
    }

    move_to_row(
        stdout,
        hardware_cursor_row,
        prev_viewport_top,
        move_target,
        viewport_top,
    )?;
    if append_start {
        queue!(stdout, Print("\r\n"))?;
    } else {
        queue!(stdout, MoveToColumn(0))?;
    }
    let render_end = last_changed.min(lines.len().saturating_sub(1));
    let mut final_cursor_row = if first_changed >= lines.len() {
        move_target
    } else {
        write_lines(
            stdout,
            lines,
            first_changed,
            render_end,
            theme,
            image_protocol,
        )?
    };
    if removed_rows > 0 {
        if render_end < lines.len().saturating_sub(1) {
            let move_down = lines.len() - 1 - render_end;
            queue!(stdout, MoveDown(move_down as u16))?;
            final_cursor_row = lines.len() - 1;
        }
        let clear_offset = usize::from(!lines.is_empty());
        queue!(stdout, MoveToColumn(0))?;
        if clear_offset > 0 {
            queue!(stdout, MoveDown(clear_offset as u16))?;
        }
        for row in 0..removed_rows {
            queue!(stdout, Clear(ClearType::CurrentLine))?;
            if row + 1 < removed_rows {
                queue!(stdout, MoveDown(1))?;
            }
        }
        let move_back = removed_rows - 1 + clear_offset;
        if move_back > 0 {
            queue!(stdout, MoveUp(move_back as u16))?;
        }
    }

    state.hardware_cursor_row = final_cursor_row;
    state.max_lines_rendered = state.max_lines_rendered.max(lines.len());
    state.previous_viewport_top =
        prev_viewport_top.max(final_cursor_row.saturating_add(1).saturating_sub(height));
    position_cursor(stdout, state, cursor, show_cursor)?;
    state.previous_content_len = content_len;
    state.previous_width = width;
    state.previous_height = height as u16;
    Ok(RenderProgress::Complete)
}

#[derive(Debug, Clone)]
pub(super) struct HistoryReplay {
    pub(super) state: RenderState,
    pub(super) cursor: Cursor,
    pub(super) show_cursor: bool,
    pub(super) next_row: usize,
}

impl HistoryReplay {
    fn supported(previous: &RenderState, lines: &[StyledLine], paint: PaintContext<'_>) -> bool {
        paint.height >= REPLAY_REGION_ROWS
            && lines.len() >= paint.height
            && replay_rows_before_viewport(paint) > 0
            && previous.previous_history.image_ids().is_empty()
            && previous.previous_painted_rows.iter().all(replay_text_only)
            && paint.history.image_ids().is_empty()
            && paint
                .history
                .chunks()
                .iter()
                .all(|chunk| chunk.iter().all(replay_text_only))
            && lines.iter().all(replay_text_only)
            && (previous.linked_replay_supported
                || replay_history_rows(paint.history, paint.history_prefix_rows)
                    .chain(lines.iter())
                    .all(|line| {
                        !line
                            .segments
                            .iter()
                            .any(|segment| segment.link_uri().is_some_and(link_uri_safe))
                    }))
    }

    pub(super) fn accepts(&self, lines: &[StyledLine], paint: PaintContext<'_>) -> bool {
        if self.state.previous_width != paint.width
            || self.state.previous_height as usize != paint.height
            || !Self::supported(&self.state, lines, paint)
            || replay_rows_before_viewport(paint) < self.next_row
        {
            return false;
        }
        let shared = self
            .next_row
            .min(self.state.previous_logical_origin)
            .min(self.state.previous_history.rows())
            .min(paint.history_prefix_rows)
            .min(paint.history.rows());
        if shared_history_prefix(&self.state.previous_history, paint.history, shared) != shared {
            return false;
        }
        let previous = replay_history_rows(
            &self.state.previous_history,
            self.state.previous_logical_origin,
        )
        .chain(self.state.previous_painted_rows.iter());
        let current =
            replay_history_rows(paint.history, paint.history_prefix_rows).chain(lines.iter());
        previous
            .zip(current)
            .skip(shared)
            .take(self.next_row - shared)
            .all(|(old, new)| old == new)
    }

    pub(super) fn update(
        &mut self,
        lines: Vec<StyledLine>,
        paint: PaintContext<'_>,
        overlays: &[Overlay<'_>],
    ) -> Vec<usize> {
        let previous = &self.state.previous_painted_rows
            [self.state.previous_painted_rows.len() - paint.height..];
        let current = &lines[lines.len() - paint.height..];
        let changed_rows = previous
            .iter()
            .zip(current)
            .enumerate()
            .filter_map(|(row, (old, new))| (old != new).then_some(row))
            .collect();
        record_full_render(&mut self.state, lines.len(), paint, lines.len());
        self.state.hardware_cursor_row = viewport_cursor_row(
            paint.cursor.row,
            self.state.previous_viewport_top,
            paint.height,
        );
        self.state.previous_logical_origin = paint.history_prefix_rows;
        self.state.previous_painted_origin = paint.history_prefix_rows;
        self.state.previous_logical_row_heights = vec![1; lines.len()];
        self.state.previous_painted_rows = lines;
        self.state.previous_history = paint.history.clone();
        self.state.previous_has_overlays = !overlays.is_empty();
        self.cursor = paint.cursor;
        self.show_cursor = paint.show_cursor;
        changed_rows
    }

    pub(super) fn advance(
        &mut self,
        output: &mut impl Write,
        changed_rows: &[usize],
        theme: &Theme,
    ) -> anyhow::Result<RenderProgress> {
        let paint = self.paint_context(theme);
        let lines = &self.state.previous_painted_rows;
        let total = replay_rows_before_viewport(paint);
        let mut frame = Vec::new();
        queue!(frame, BeginSynchronizedUpdate, Hide)?;
        let visible = &lines[lines.len() - paint.height..];
        for &row in changed_rows {
            queue!(frame, crossterm::cursor::MoveTo(0, row as u16))?;
            write_lines(&mut frame, visible, row, row, theme, None)?;
        }
        let mut suffix = Vec::new();
        queue!(
            suffix,
            Print("\r\n"),
            Print(RESET_SCROLL_REGION),
            crossterm::cursor::MoveTo(0, 0)
        )?;
        write_lines(&mut suffix, visible, 0, REPLAY_REGION_ROWS - 1, theme, None)?;
        write_replay_cursor(&mut suffix, paint)?;
        queue!(suffix, EndSynchronizedUpdate)?;
        queue!(
            frame,
            Print(SET_REPLAY_REGION),
            crossterm::cursor::MoveTo(0, 0)
        )?;
        let mut next = self.next_row;
        for line in replay_history_rows(paint.history, paint.history_prefix_rows)
            .chain(lines.iter())
            .skip(next)
            .take((total - next).min(HISTORY_REPLAY_BATCH_ROWS))
        {
            let mut row = Vec::new();
            write_lines(&mut row, std::slice::from_ref(line), 0, 0, theme, None)?;
            queue!(row, Print("\r\n"))?;
            if frame.len() + row.len() + suffix.len() > REPLAY_BATCH_BYTES {
                break;
            }
            frame.extend(row);
            next += 1;
        }
        if next == self.next_row && next < total {
            // An atomic row or refreshed viewport can exceed the cooperative allowance.
            return self.finish_synchronously(output, theme);
        }
        if next == self.next_row {
            frame.clear();
            queue!(frame, BeginSynchronizedUpdate, Hide)?;
            write_replay_viewport(&mut frame, lines, paint)?;
            queue!(frame, EndSynchronizedUpdate)?;
        } else {
            frame.extend(suffix);
        }
        output.write_all(&frame)?;
        output.flush()?;
        self.next_row = next;
        Ok(if next == total {
            RenderProgress::Complete
        } else {
            RenderProgress::Pending
        })
    }

    fn paint_context<'a>(&'a self, theme: &'a Theme) -> PaintContext<'a> {
        PaintContext {
            width: self.state.previous_width,
            height: self.state.previous_height as usize,
            cursor: self.cursor,
            show_cursor: self.show_cursor,
            theme,
            image_protocol: None,
            cell_pixels: None,
            content_len: self.state.previous_painted_rows.len(),
            history: &self.state.previous_history,
            history_prefix_rows: self.state.previous_logical_origin,
        }
    }

    fn finish_synchronously(
        &mut self,
        output: &mut impl Write,
        theme: &Theme,
    ) -> anyhow::Result<RenderProgress> {
        let mut candidate = self.state.clone();
        queue!(output, BeginSynchronizedUpdate, Print(RESET_SCROLL_REGION))?;
        full_render(
            output,
            &mut candidate,
            &self.state.previous_painted_rows,
            self.paint_context(theme),
            true,
        )?;
        queue!(output, EndSynchronizedUpdate)?;
        output.flush()?;
        self.state = candidate;
        Ok(RenderProgress::Complete)
    }
}

fn replay_rows_before_viewport(paint: PaintContext<'_>) -> usize {
    paint.history_prefix_rows.min(paint.history.rows())
        + paint.content_len.saturating_sub(paint.height)
}

fn replay_history_rows(
    history: &HistorySnapshot,
    rows: usize,
) -> impl Iterator<Item = &StyledLine> {
    history
        .chunks()
        .iter()
        .flat_map(|chunk| chunk.iter())
        .take(rows)
}

fn replay_text_only(line: &StyledLine) -> bool {
    line.image.is_none() && line.image_owner.is_none()
}

fn write_replay_preview(
    output: &mut impl Write,
    lines: &[StyledLine],
    paint: PaintContext<'_>,
) -> anyhow::Result<()> {
    queue!(
        output,
        Hide,
        Print(RESET_SCROLL_REGION),
        Clear(ClearType::All),
        crossterm::cursor::MoveTo(0, 0),
        Clear(ClearType::Purge)
    )?;
    write_replay_viewport(output, lines, paint)
}

fn write_replay_viewport(
    output: &mut impl Write,
    lines: &[StyledLine],
    paint: PaintContext<'_>,
) -> anyhow::Result<()> {
    queue!(output, crossterm::cursor::MoveTo(0, 0))?;
    let visible = &lines[lines.len() - paint.height..];
    write_lines(output, visible, 0, visible.len() - 1, paint.theme, None)?;
    write_replay_cursor(output, paint)
}

fn write_replay_cursor(output: &mut impl Write, paint: PaintContext<'_>) -> anyhow::Result<()> {
    let top = paint.content_len - paint.height;
    let row = viewport_cursor_row(paint.cursor.row, top, paint.height) - top;
    queue!(
        output,
        crossterm::cursor::MoveTo(paint.cursor.col, row as u16)
    )?;
    if paint.show_cursor {
        queue!(output, Show)?;
    } else {
        queue!(output, Hide)?;
    }
    Ok(())
}

pub(super) fn replace_history_frame(
    stdout: &mut impl Write,
    state: &mut RenderState,
    lines: &[StyledLine],
    paint: PaintContext<'_>,
    mode: RenderMode,
) -> anyhow::Result<RenderProgress> {
    if mode == RenderMode::Cooperative && HistoryReplay::supported(state, lines, paint) {
        write_replay_preview(stdout, lines, paint)?;
        record_full_render(state, lines.len(), paint, lines.len());
        state.hardware_cursor_row =
            viewport_cursor_row(paint.cursor.row, state.previous_viewport_top, paint.height);
        return Ok(RenderProgress::Pending);
    }
    full_render(stdout, state, lines, paint, true)?;
    Ok(RenderProgress::Complete)
}

fn full_render(
    stdout: &mut impl Write,
    state: &mut RenderState,
    lines: &[StyledLine],
    paint: PaintContext<'_>,
    clear: bool,
) -> anyhow::Result<()> {
    let PaintContext {
        height,
        cursor,
        show_cursor,
        theme,
        image_protocol,
        ..
    } = paint;
    // Do not make the current viewport wait behind a full scrollback replay.
    // The following replacement purges this preview, so it cannot duplicate history.
    if clear && height > 0 && (paint.history_prefix_rows > 0 || lines.len() > height) {
        render_visible_preview(stdout, state, lines, paint)?;
    }
    queue!(stdout, Hide)?;
    if clear {
        delete_kitty_images(stdout, &state.previous_painted_rows, image_protocol)?;
        queue!(
            stdout,
            Clear(ClearType::All),
            crossterm::cursor::MoveTo(0, 0),
            // A forced full redraw re-emits the retained transcript tail. Purge the old
            // terminal scrollback first so those rows cannot accumulate as duplicate
            // session history after resize, origin discontinuity, or renderer recovery.
            // Incremental renders do not take this path and therefore preserve native
            // scrollback. The order is intentional: clear the viewport, return home,
            // then discard only the stale scrollback before writing the replacement frame.
            Clear(ClearType::Purge)
        )?;
    }

    write_history_range(stdout, paint, 0, paint.history_prefix_rows)?;
    if !lines.is_empty() {
        write_lines(stdout, lines, 0, lines.len() - 1, theme, image_protocol)?;
    }

    let max_lines = if clear {
        lines.len()
    } else {
        state.max_lines_rendered.max(lines.len())
    };
    record_full_render(state, lines.len(), paint, max_lines);
    position_cursor(stdout, state, cursor, show_cursor)?;
    Ok(())
}

fn record_full_render(
    state: &mut RenderState,
    rows: usize,
    paint: PaintContext<'_>,
    max_lines: usize,
) {
    state.previous_content_len = paint.content_len;
    state.previous_width = paint.width;
    state.previous_height = paint.height as u16;
    state.max_lines_rendered = max_lines;
    state.previous_viewport_top = rows.saturating_sub(paint.height);
    state.hardware_cursor_row = rows.saturating_sub(1);
}

fn render_visible_preview(
    stdout: &mut impl Write,
    state: &mut RenderState,
    lines: &[StyledLine],
    mut paint: PaintContext<'_>,
) -> anyhow::Result<()> {
    let start = lines.len().saturating_sub(paint.height);
    let mut visible = lines[start..].to_vec();
    // A clipped image continuation has no image header; only full replay can restore it.
    for line in visible
        .iter_mut()
        .take_while(|line| line.image_owner.is_some())
    {
        *line = StyledLine::new(String::new(), ThemeColor::Default);
    }
    paint.show_cursor &= paint.cursor.row >= start;
    paint.cursor.row = paint.cursor.row.saturating_sub(start);
    paint.content_len = visible.len();
    paint.history_prefix_rows = 0;
    full_render(stdout, state, &visible, paint, true)?;
    // Flushing alone does not commit a synchronized frame; end it before replay starts.
    queue!(stdout, EndSynchronizedUpdate)?;
    stdout.flush()?;
    queue!(stdout, BeginSynchronizedUpdate)?;
    Ok(())
}

fn write_history_range(
    stdout: &mut impl Write,
    paint: PaintContext<'_>,
    start: usize,
    end: usize,
) -> anyhow::Result<usize> {
    let mut painted_rows = 0;
    for chunk in paint.history.row_chunks(start, end.saturating_sub(start)) {
        for batch in chunk.chunks(HISTORY_REPLAY_BATCH_ROWS) {
            let (lines, _, _) = prepare_owned_image_lines(
                batch.to_vec(),
                paint.width,
                paint.image_protocol,
                paint.cell_pixels,
                Cursor { row: 0, col: 0 },
            );
            write_lines(
                stdout,
                &lines,
                0,
                lines.len() - 1,
                paint.theme,
                paint.image_protocol,
            )?;
            queue!(stdout, Print("\r\n"))?;
            painted_rows += lines.len();
        }
    }
    Ok(painted_rows)
}

fn expand_changed_range_for_images(
    previous: &[StyledLine],
    lines: &[StyledLine],
    first_changed: usize,
    last_changed: usize,
) -> (usize, usize) {
    let mut expanded = (first_changed, last_changed);
    for source in [previous, lines] {
        for (row, line) in source.iter().enumerate() {
            let Some(size) = line.image_size else {
                continue;
            };
            let end = row + usize::from(size.rows) - 1;
            if row <= last_changed && end >= first_changed {
                expanded.0 = expanded.0.min(row);
                expanded.1 = expanded.1.max(end);
            }
        }
    }
    expanded
}

fn history_prefix_changed(
    previous_history: &HistorySnapshot,
    current_history: &HistorySnapshot,
    rows: usize,
) -> bool {
    shared_history_prefix(previous_history, current_history, rows) != rows
}

fn changed_range(previous: &[StyledLine], lines: &[StyledLine]) -> (Option<usize>, Option<usize>) {
    let mut first_changed = None;
    let mut last_changed = None;
    for row in 0..previous.len().max(lines.len()) {
        if previous.get(row) != lines.get(row) {
            first_changed.get_or_insert(row);
            last_changed = Some(row);
        }
    }
    (first_changed, last_changed)
}

pub(super) fn move_to_row(
    stdout: &mut impl Write,
    hardware_cursor_row: usize,
    prev_viewport_top: usize,
    target_row: usize,
    viewport_top: usize,
) -> anyhow::Result<()> {
    let current_screen_row = hardware_cursor_row.saturating_sub(prev_viewport_top) as isize;
    let target_screen_row = target_row.saturating_sub(viewport_top) as isize;
    match target_screen_row - current_screen_row {
        diff if diff > 0 => queue!(stdout, MoveDown(diff as u16))?,
        diff if diff < 0 => queue!(stdout, MoveUp((-diff) as u16))?,
        _ => {}
    }
    Ok(())
}

fn viewport_cursor_row(row: usize, top: usize, height: usize) -> usize {
    row.clamp(top, top.saturating_add(height.saturating_sub(1)))
}

fn position_cursor(
    stdout: &mut impl Write,
    state: &mut RenderState,
    cursor: Cursor,
    show: bool,
) -> anyhow::Result<()> {
    let cursor_row = viewport_cursor_row(
        cursor.row,
        state.previous_viewport_top,
        usize::from(state.previous_height),
    );
    move_to_row(
        stdout,
        state.hardware_cursor_row,
        state.previous_viewport_top,
        cursor_row,
        state.previous_viewport_top,
    )?;
    queue!(stdout, MoveToColumn(cursor.col))?;
    if show {
        queue!(stdout, Show)?;
    } else {
        queue!(stdout, Hide)?;
    }
    state.hardware_cursor_row = cursor_row;
    Ok(())
}

fn write_lines<W: Write>(
    stdout: &mut W,
    lines: &[StyledLine],
    start: usize,
    end: usize,
    theme: &Theme,
    protocol: Option<ImageProtocol>,
) -> anyhow::Result<usize> {
    let mut row = start;
    while row <= end {
        if row > start {
            queue!(stdout, Print("\r\n"))?;
        }
        let line = &lines[row];
        let rows = line.image_size.map_or(1, |size| usize::from(size.rows));
        let rows = rows.min(end - row + 1);
        queue!(stdout, Clear(ClearType::CurrentLine))?;
        for _ in 1..rows {
            queue!(stdout, Print("\r\n"), Clear(ClearType::CurrentLine))?;
        }
        if rows > 1 {
            queue!(stdout, MoveUp((rows - 1) as u16))?;
        }
        write_line(stdout, line, theme, protocol)?;
        if protocol == Some(ImageProtocol::Kitty) && rows > 1 {
            queue!(stdout, MoveDown((rows - 1) as u16))?;
        }
        row += rows;
    }
    Ok(row.saturating_sub(1))
}

pub(super) fn delete_kitty_images<W: Write>(
    stdout: &mut W,
    lines: &[StyledLine],
    protocol: Option<ImageProtocol>,
) -> anyhow::Result<()> {
    if protocol != Some(ImageProtocol::Kitty) {
        return Ok(());
    }
    for image in lines.iter().filter_map(|line| line.image.as_ref()) {
        queue!(stdout, Print(delete_kitty_image(image.id())))?;
    }
    Ok(())
}

#[cfg(test)]
mod paint_tests {
    use super::super::write_segment;
    use super::*;
    use crate::StyledSegment;
    use std::io;

    #[test]
    fn linked_segment_uses_complete_osc8_destination() {
        let segment = StyledSegment::new("wrapped label", ThemeColor::Default)
            .with_underline(true)
            .with_link_uri(Some("https://example.com/full/destination".to_string()));
        let mut output = Vec::new();

        write_segment(&mut output, &segment).unwrap();

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "\x1b]8;;https://example.com/full/destination\x1b\\wrapped label\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn no_cursor_stays_hidden_on_full_and_unchanged_frames() {
        let lines = vec![StyledLine::new("dashboard", ThemeColor::Default)];
        let theme = Theme::default();
        let mut state = RenderState::default();
        let history = HistorySnapshot::default();
        let paint = PaintContext {
            width: 80,
            height: 24,
            cursor: Cursor { row: 0, col: 0 },
            show_cursor: false,
            theme: &theme,
            image_protocol: None,
            cell_pixels: None,
            content_len: lines.len(),
            history: &history,
            history_prefix_rows: 0,
        };
        let mut output = Vec::new();
        render_diff(
            &mut output,
            &mut state,
            &lines,
            paint,
            false,
            HistoryChange::Unchanged,
            RenderMode::Synchronous,
        )
        .unwrap();
        assert!(output.ends_with(b"\x1b[?25l"));
        state.previous_painted_rows = lines.clone();
        output.clear();
        render_diff(
            &mut output,
            &mut state,
            &lines,
            paint,
            false,
            HistoryChange::Unchanged,
            RenderMode::Synchronous,
        )
        .unwrap();
        assert!(output.ends_with(b"\x1b[?25l"));
    }

    #[derive(Default)]
    struct FlushedOutput {
        pending: Vec<u8>,
        frames: Vec<String>,
    }

    impl Write for FlushedOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.pending.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.frames
                .push(String::from_utf8(std::mem::take(&mut self.pending)).unwrap());
            Ok(())
        }
    }

    #[test]
    fn replacement_commits_visible_editor_and_footer_before_history_replay() {
        let history = HistorySnapshot::new(
            vec![
                (0..3_000)
                    .map(|index| StyledLine::new(format!("history-{index}"), ThemeColor::Default))
                    .collect::<Vec<_>>()
                    .into(),
            ],
            Vec::new(),
        );
        let mut tail = history.tail(48);
        tail.extend(["editor", "footer"].map(|text| StyledLine::new(text, ThemeColor::Default)));
        let theme = Theme::default();
        let paint = PaintContext {
            width: 80,
            height: 24,
            cursor: Cursor { row: 48, col: 3 },
            show_cursor: true,
            theme: &theme,
            image_protocol: None,
            cell_pixels: None,
            content_len: tail.len(),
            history: &history,
            history_prefix_rows: history.rows() - 48,
        };
        let mut state = RenderState {
            previous_painted_rows: vec![
                StyledLine::new("previous-session", ThemeColor::Default);
                tail.len()
            ],
            previous_width: 80,
            previous_height: 24,
            previous_viewport_top: 26,
            hardware_cursor_row: 48,
            previous_content_len: tail.len(),
            ..RenderState::default()
        };
        let mut output = FlushedOutput::default();
        queue!(output, BeginSynchronizedUpdate).unwrap();
        render_diff(
            &mut output,
            &mut state,
            &tail,
            paint,
            false,
            HistoryChange::Invalidated,
            RenderMode::Synchronous,
        )
        .unwrap();
        queue!(output, EndSynchronizedUpdate).unwrap();
        output.flush().unwrap();

        assert_eq!(output.frames.len(), 2);
        let visible = &output.frames[0];
        assert!(visible.starts_with("\x1b[?2026h"));
        assert!(visible.ends_with("\x1b[?2026l"));
        assert!(visible.contains("editor") && visible.contains("footer"));
        assert!(!visible.contains("previous-session"));
        assert_eq!(visible.matches("history-").count(), 22);
        assert!(!visible.contains("history-0"));
        let replacement = &output.frames[1];
        assert!(replacement.starts_with("\x1b[?2026h"));
        assert!(replacement.ends_with("\x1b[?2026l"));
        assert!(replacement.find("\x1b[3J").unwrap() < replacement.find("history-0").unwrap());
        assert_eq!(replacement.matches("history-").count(), 3_000);
        assert_eq!(replacement.matches("editor").count(), 1);
        assert_eq!(replacement.matches("footer").count(), 1);
        assert_eq!(state.previous_viewport_top, 26);
        assert_eq!(state.hardware_cursor_row, 48);
    }
}

#[cfg(test)]
mod terminal_tests {
    use crate::StyledSegment;

    use super::super::frame::compose_owned_overlays;
    use super::super::{Frame, TuiRenderer};
    use super::*;
    use std::io;

    const SCROLLBACK_CAPACITY: usize = 1_000;
    const PURGE_SCROLLBACK: &str = "\x1b[3J";

    fn replacement_fixture(rows: usize, width: u16, height: usize) -> (TuiRenderer, Frame) {
        let history = HistorySnapshot::new(
            vec![
                (0..rows)
                    .map(|row| {
                        StyledLine::rich_segments([
                            StyledSegment::new(format!("history-{row:04} "), ThemeColor::Success)
                                .with_link_uri(Some("https://example.com/history".to_string())),
                            StyledSegment::new("中文 e\u{301}", ThemeColor::Default),
                        ])
                    })
                    .collect::<Vec<_>>()
                    .into(),
            ],
            Vec::new(),
        );
        let mut tail = history.tail(48.min(rows));
        let logical_origin = rows - tail.len();
        let editor_row = tail.len();
        tail.extend(["editor", "footer"].map(|text| StyledLine::new(text, ThemeColor::Default)));
        let mut renderer = TuiRenderer::default().with_image_protocol(None);
        renderer.state.linked_replay_supported = true;
        renderer.state.previous_width = width;
        renderer.state.previous_height = height as u16;
        renderer.state.previous_painted_rows = lines(1);
        renderer.state.previous_logical_origin = 1;
        renderer.set_history(history);
        renderer.invalidate_history();
        (
            renderer,
            Frame {
                lines: tail,
                cursor: Some(Cursor {
                    row: editor_row,
                    col: 3,
                }),
                logical_origin,
            },
        )
    }

    #[test]
    fn ghostty_bypasses_region_only_for_linked_replay() {
        let width = 79;
        let chrome = ["task-status", "workflow-status", "session-footer"];
        for (linked, rows, height) in [(true, 769, 38), (false, 96, 12)] {
            let (mut renderer, mut frame) = replacement_fixture(rows, width, height);
            renderer.state.linked_replay_supported = false;
            if !linked {
                let history = HistorySnapshot::new(vec![lines(rows).into()], Vec::new());
                let [task, workflow, footer] =
                    chrome.map(|text| StyledLine::new(text, ThemeColor::Default));
                frame = crate::CodingFrame {
                    transcript: history.tail(48),
                    transcript_origin: history.rows() - 48,
                    status: vec![task, workflow],
                    footer: vec![footer],
                    ..crate::CodingFrame::default()
                }
                .compose(width);
                renderer.set_history(history);
            }

            let mut output = Vec::new();
            assert_eq!(
                renderer
                    .paint_frame_step(
                        &mut output,
                        frame,
                        &[],
                        width,
                        height,
                        RenderMode::Cooperative,
                    )
                    .unwrap(),
                if linked {
                    RenderProgress::Complete
                } else {
                    RenderProgress::Pending
                },
                "linked: {linked}"
            );
            if linked {
                let text = std::str::from_utf8(&output).unwrap();
                assert!(!text.contains(SET_REPLAY_REGION));
                let (_, replacement) = text.rsplit_once(PURGE_SCROLLBACK).unwrap();
                assert!(
                    replacement.contains("\x1b]8;;https://example.com/history\x1b\\history-0000")
                );
                assert_eq!(replacement.matches("history-").count(), rows);
            } else {
                while renderer.continue_to(&mut output).unwrap() == RenderProgress::Pending {}
                assert!(String::from_utf8_lossy(&output).contains(SET_REPLAY_REGION));
                let mut terminal = TestTerminal::new(width + 1, height as u16);
                terminal.process(&output);
                let rows = terminal.buffer();
                let (history, viewport) = rows.split_at(rows.len() - height);
                for marker in chrome {
                    assert!(!history.iter().any(|row| row.contains(marker)), "{marker}");
                    assert_eq!(
                        viewport.iter().filter(|row| row.contains(marker)).count(),
                        1,
                        "{marker}"
                    );
                }
            }
        }
    }

    #[test]
    fn region_replay_preserves_live_viewport_and_resumes_normal_append() {
        for (width, height) in [(31, 4), (79, 8), (119, 40)] {
            let (mut renderer, mut frame) = replacement_fixture(769, width, height);
            let mut reference = renderer.clone();
            let mut output = Vec::new();
            assert_eq!(
                renderer
                    .paint_frame_step(
                        &mut output,
                        frame.clone(),
                        &[],
                        width,
                        height,
                        RenderMode::Cooperative
                    )
                    .unwrap(),
                RenderProgress::Pending
            );
            assert_eq!(renderer.state.previous_painted_rows.len(), 1);
            assert_eq!(renderer.state.previous_history.rows(), 0);
            assert!(!String::from_utf8_lossy(&output).contains("history-0000"));
            assert!(String::from_utf8_lossy(&output).contains("editor"));
            let mut emitted = Vec::new();
            let mut collect_batch = |bytes: &[u8]| {
                assert!(bytes.len() <= REPLAY_BATCH_BYTES);
                let text = String::from_utf8_lossy(bytes);
                let Some((_, region)) = text.split_once(SET_REPLAY_REGION) else {
                    return;
                };
                let (region, _) = region.split_once(RESET_SCROLL_REGION).unwrap();
                let rows = region
                    .match_indices("history-")
                    .map(|(start, _)| {
                        region[start + "history-".len()..][..4]
                            .parse::<usize>()
                            .unwrap()
                    })
                    .collect::<Vec<_>>();
                assert!(rows.len() <= HISTORY_REPLAY_BATCH_ROWS);
                emitted.extend(rows);
            };
            assert!(output.ends_with(b"\x1b[?2026l"));
            let mut parser = vt100::Parser::new(height as u16, width + 1, SCROLLBACK_CAPACITY);
            parser.process(&output);
            output.clear();
            assert_eq!(
                renderer.continue_to(&mut output).unwrap(),
                RenderProgress::Pending
            );
            assert!(output.len() <= REPLAY_BATCH_BYTES);
            assert!(
                output
                    .windows(SET_REPLAY_REGION.len())
                    .any(|bytes| bytes == SET_REPLAY_REGION.as_bytes())
            );
            assert!(!String::from_utf8_lossy(&output).contains("editor"));
            assert!(!String::from_utf8_lossy(&output).contains("footer"));
            collect_batch(&output);
            parser.process(&output);
            let editor_row = frame.lines.len() - 2;
            frame.lines[editor_row].text = "editor-中文".to_string();
            output.clear();
            assert_eq!(
                renderer
                    .paint_frame_step(
                        &mut output,
                        frame.clone(),
                        &[],
                        width,
                        height,
                        RenderMode::Cooperative
                    )
                    .unwrap(),
                RenderProgress::Pending
            );
            collect_batch(&output);
            parser.process(&output);
            assert!(parser.screen().contents().contains("editor-中文"));
            assert_eq!(parser.screen().cursor_position(), ((height - 2) as u16, 3));
            let mut wrapped = frame.clone();
            wrapped.lines.insert(
                editor_row + 1,
                StyledLine::new("wrapped-editor", ThemeColor::Default),
            );
            wrapped.cursor = Some(Cursor {
                row: editor_row + 1,
                col: 3,
            });
            for edited in [wrapped, frame.clone()] {
                output.clear();
                assert_eq!(
                    renderer
                        .paint_frame_step(
                            &mut output,
                            edited,
                            &[],
                            width,
                            height,
                            RenderMode::Cooperative
                        )
                        .unwrap(),
                    RenderProgress::Pending
                );
                assert!(!String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
                collect_batch(&output);
                parser.process(&output);
            }
            let mut calls = 0;
            while renderer.pending_replay.is_some() {
                assert_eq!(renderer.state.previous_history.rows(), 0);
                output.clear();
                renderer.continue_to(&mut output).unwrap();
                assert!(output.len() <= REPLAY_BATCH_BYTES);
                assert!(output.ends_with(b"\x1b[?2026l"));
                assert!(!String::from_utf8_lossy(&output).contains("editor"));
                collect_batch(&output);
                parser.process(&output);
                calls += 1;
                assert!(calls < 100);
            }
            assert_eq!(renderer.state.previous_history.rows(), 769);
            // vt100 models the viewport but does not save partial-region scrollback.
            assert_eq!(emitted, (0..769 + 2 - height).collect::<Vec<_>>());
            let mut expected = Vec::new();
            reference
                .paint_frame_step(
                    &mut expected,
                    frame.clone(),
                    &[],
                    width,
                    height,
                    RenderMode::Synchronous,
                )
                .unwrap();
            let mut expected_parser =
                vt100::Parser::new(height as u16, width + 1, SCROLLBACK_CAPACITY);
            expected_parser.process(&expected);
            assert_eq!(
                parser.screen().contents_formatted(),
                expected_parser.screen().contents_formatted()
            );
            output.clear();
            assert_eq!(
                renderer
                    .paint_frame_step(
                        &mut output,
                        frame,
                        &[],
                        width,
                        height,
                        RenderMode::Cooperative
                    )
                    .unwrap(),
                RenderProgress::Complete
            );
            assert!(!String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
            assert!(!String::from_utf8_lossy(&output).contains(SET_REPLAY_REGION));
            let (mut appended_reference, appended) = replacement_fixture(770, width, height);
            renderer.set_history(appended_reference.history.clone());
            output.clear();
            assert_eq!(
                renderer
                    .paint_frame_step(
                        &mut output,
                        appended.clone(),
                        &[],
                        width,
                        height,
                        RenderMode::Cooperative
                    )
                    .unwrap(),
                RenderProgress::Complete
            );
            assert!(!String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
            parser.process(&output);
            let mut appended_expected = Vec::new();
            appended_reference
                .paint_frame_step(
                    &mut appended_expected,
                    appended,
                    &[],
                    width,
                    height,
                    RenderMode::Synchronous,
                )
                .unwrap();
            let mut appended_parser =
                vt100::Parser::new(height as u16, width + 1, SCROLLBACK_CAPACITY);
            appended_parser.process(&appended_expected);
            assert_eq!(
                parser.screen().contents_formatted(),
                appended_parser.screen().contents_formatted()
            );
        }
    }

    #[test]
    fn replay_finishes_without_purging_when_origin_exceeds_available_history() {
        let (mut renderer, mut frame) = replacement_fixture(97, 79, 8);
        // The bounded paint tail can drop live rows not present in retained history.
        frame.logical_origin = 120;
        frame.lines = lines(12);
        frame.cursor = Some(Cursor { row: 11, col: 3 });
        let mut preview = Vec::new();
        let mut progress = renderer
            .paint_frame_step(&mut preview, frame, &[], 79, 8, RenderMode::Cooperative)
            .unwrap();
        assert_eq!(progress, RenderProgress::Pending);
        for _ in 0..4 {
            let mut batch = Vec::new();
            progress = renderer.continue_to(&mut batch).unwrap();
            assert!(!String::from_utf8_lossy(&batch).contains(PURGE_SCROLLBACK));
            if progress == RenderProgress::Complete {
                break;
            }
        }
        assert_eq!(progress, RenderProgress::Complete);
    }

    #[test]
    fn oversized_atomic_row_uses_synchronous_replacement_without_partial_region() {
        let (mut renderer, mut frame) = replacement_fixture(97, 79, 8);
        let line = StyledLine::rich_segments([StyledSegment::new("linked", ThemeColor::Default)
            .with_link_uri(Some(format!(
                "https://example.com/{}",
                "x".repeat(REPLAY_BATCH_BYTES)
            )))]);
        let history = HistorySnapshot::new(vec![vec![line; 97].into()], Vec::new());
        frame.lines = history.tail(48);
        frame
            .lines
            .extend(["editor", "footer"].map(|text| StyledLine::new(text, ThemeColor::Default)));
        renderer.set_history(history);
        assert_eq!(
            renderer
                .paint_frame_step(&mut Vec::new(), frame, &[], 79, 8, RenderMode::Cooperative)
                .unwrap(),
            RenderProgress::Pending
        );
        let mut output = Vec::new();
        assert_eq!(
            renderer.continue_to(&mut output).unwrap(),
            RenderProgress::Complete
        );
        assert!(!String::from_utf8_lossy(&output).contains(SET_REPLAY_REGION));
        assert_eq!(renderer.state.previous_history.rows(), 97);
    }

    struct CutOutput {
        remaining: usize,
        flush_error: bool,
        accepted: Vec<u8>,
    }

    impl Write for CutOutput {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Err(io::Error::other("injected write failure"));
            }
            let written = bytes.len().min(self.remaining);
            self.accepted.extend_from_slice(&bytes[..written]);
            self.remaining -= written;
            Ok(written)
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.flush_error {
                Err(io::Error::other("injected flush failure"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn failed_or_resized_replay_restarts_without_committing_partial_history() {
        for (remaining, flush_error) in [
            (1, false),
            (40, false),
            (83, false),
            (121, false),
            (4000, false),
            (usize::MAX, true),
        ] {
            let (mut renderer, frame) = replacement_fixture(257, 79, 8);
            let mut reference = renderer.clone();
            let mut stream = Vec::new();
            renderer
                .paint_frame_step(
                    &mut stream,
                    frame.clone(),
                    &[],
                    79,
                    8,
                    RenderMode::Cooperative,
                )
                .unwrap();
            let mut failure = CutOutput {
                remaining,
                flush_error,
                accepted: Vec::new(),
            };
            assert!(renderer.continue_to(&mut failure).is_err());
            stream.extend_from_slice(&failure.accepted);
            assert!(renderer.pending_replay.is_none());
            assert_eq!(renderer.state.previous_history.rows(), 0);
            let mut output = Vec::new();
            assert_eq!(
                renderer
                    .paint_frame_step(
                        &mut output,
                        frame.clone(),
                        &[],
                        79,
                        8,
                        RenderMode::Cooperative
                    )
                    .unwrap(),
                RenderProgress::Pending
            );
            assert!(String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
            stream.extend_from_slice(&output);
            while renderer.pending_replay.is_some() {
                output.clear();
                renderer.continue_to(&mut output).unwrap();
                stream.extend_from_slice(&output);
            }
            assert_eq!(renderer.state.previous_history.rows(), 257);
            let mut expected = Vec::new();
            reference
                .paint_frame_step(&mut expected, frame, &[], 79, 8, RenderMode::Synchronous)
                .unwrap();
            let mut recovered = vt100::Parser::new(8, 80, SCROLLBACK_CAPACITY);
            let mut clean = vt100::Parser::new(8, 80, SCROLLBACK_CAPACITY);
            recovered.process(&stream);
            clean.process(&expected);
            assert_eq!(
                recovered.screen().state_formatted(),
                clean.screen().state_formatted()
            );
        }
        let (mut renderer, frame) = replacement_fixture(257, 79, 8);
        renderer
            .paint_frame_step(
                &mut Vec::new(),
                frame.clone(),
                &[],
                79,
                8,
                RenderMode::Cooperative,
            )
            .unwrap();
        renderer.continue_to(&mut Vec::new()).unwrap();
        let mut output = Vec::new();
        assert_eq!(
            renderer
                .paint_frame_step(
                    &mut output,
                    frame.clone(),
                    &[],
                    39,
                    4,
                    RenderMode::Cooperative
                )
                .unwrap(),
            RenderProgress::Pending
        );
        assert!(String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
        assert_eq!(renderer.pending_replay.as_ref().unwrap().next_row, 0);
        let history = HistorySnapshot::new(
            vec![vec![StyledLine::new("different history", ThemeColor::Default); 257].into()],
            Vec::new(),
        );
        renderer.set_history(history);
        renderer.continue_to(&mut Vec::new()).unwrap();
        output.clear();
        assert_eq!(
            renderer
                .paint_frame_step(&mut output, frame, &[], 39, 4, RenderMode::Cooperative)
                .unwrap(),
            RenderProgress::Pending
        );
        assert!(String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
    }

    #[test]
    fn parking_primary_clears_chrome_and_preserves_history_on_resume() {
        let (width, height) = (79, 8);
        for mode in [RenderMode::Synchronous, RenderMode::Cooperative] {
            let (mut renderer, frame) = replacement_fixture(257, width, height);
            let mut terminal = TestTerminal::new(width + 1, height as u16);
            let mut output = Vec::new();
            renderer
                .paint_frame_step(&mut output, frame.clone(), &[], width, height, mode)
                .unwrap();
            terminal.process(&output);
            let before = terminal.buffer();
            let chrome_row = before.len() - 2;
            assert_eq!(&before[chrome_row..], ["editor", "footer"]);

            output.clear();
            renderer.park_primary_to(&mut output).unwrap();
            assert!(!String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
            terminal.process(&output);
            let parked = terminal.buffer();
            assert_eq!(&parked[..chrome_row], &before[..chrome_row]);
            assert_eq!(&parked[chrome_row..], ["", ""]);
            assert_eq!(terminal.parser.screen().cursor_position(), (6, 0));

            output.clear();
            renderer
                .paint_frame_step(&mut output, frame.clone(), &[], width, height, mode)
                .unwrap();
            assert!(!String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
            terminal.process(&output);
            let resumed = terminal.buffer();
            assert_eq!(
                &resumed[resumed.len() - height..],
                &before[before.len() - height..]
            );
            assert_eq!(terminal.parser.screen().cursor_position(), (6, 3));
        }
    }

    #[test]
    fn finish_leaves_the_shell_below_the_frame() {
        for mode in [RenderMode::Synchronous, RenderMode::Cooperative] {
            let (width, height) = (79, 8);
            let (mut renderer, mut frame) = replacement_fixture(257, width, height);
            frame.cursor = Some(Cursor {
                row: frame.lines.len() - 1,
                col: 0,
            });
            let mut terminal = TestTerminal::new(width + 1, height as u16);
            let mut output = Vec::new();
            renderer
                .paint_frame_step(&mut output, frame, &[], width, height, mode)
                .unwrap();
            terminal.process(&output);
            assert_eq!(terminal.parser.screen().cursor_position(), (7, 0));
            output.clear();
            renderer.finish_to(&mut output).unwrap();
            terminal.process(&output);
            terminal.process(b"shell-prompt");
            let rows = terminal.buffer();
            let footer = rows
                .iter()
                .position(|row| row.trim_end() == "footer")
                .unwrap();
            assert_eq!(
                rows.get(footer + 1).map(String::as_str),
                Some("shell-prompt"),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn interrupted_finish_does_not_promote_partial_history() {
        let (mut renderer, frame) = replacement_fixture(257, 79, 8);
        renderer
            .paint_frame_step(
                &mut Vec::new(),
                frame.clone(),
                &[],
                79,
                8,
                RenderMode::Cooperative,
            )
            .unwrap();
        assert!(
            renderer
                .finish_to(&mut CutOutput {
                    remaining: usize::MAX,
                    flush_error: true,
                    accepted: Vec::new()
                })
                .is_err()
        );
        assert_eq!(renderer.state.previous_history.rows(), 0);
        assert!(renderer.pending_replay.is_none());
        let mut output = Vec::new();
        assert_eq!(
            renderer
                .paint_frame_step(&mut output, frame, &[], 79, 8, RenderMode::Cooperative)
                .unwrap(),
            RenderProgress::Pending
        );
        assert!(String::from_utf8_lossy(&output).contains(PURGE_SCROLLBACK));
    }

    struct TestTerminal {
        parser: vt100::Parser,
        state: RenderState,
        history: HistorySnapshot,
        has_overlays: bool,
    }

    impl TestTerminal {
        fn new(width: u16, height: u16) -> Self {
            let mut parser = vt100::Parser::new(height, width, SCROLLBACK_CAPACITY);
            for row in 0..height + 2 {
                parser.process(format!("shell-{row}\r\n").as_bytes());
            }
            Self {
                parser,
                state: RenderState {
                    clear_on_shrink: false,
                    ..RenderState::default()
                },
                history: HistorySnapshot::default(),
                has_overlays: false,
            }
        }

        fn paint(&mut self, lines: &[StyledLine], change: HistoryChange) -> Vec<u8> {
            let prefix = self.history.rows().saturating_sub(lines.len());
            self.paint_at(lines, prefix, change)
        }

        fn paint_at(
            &mut self,
            lines: &[StyledLine],
            prefix: usize,
            change: HistoryChange,
        ) -> Vec<u8> {
            let (height, width) = self.parser.screen().size();
            let paint = PaintContext {
                width: width - 1,
                height: height as usize,
                cursor: Cursor {
                    row: lines.len().saturating_sub(1),
                    col: 0,
                },
                show_cursor: !lines.is_empty(),
                theme: &Theme::default(),
                image_protocol: None,
                cell_pixels: None,
                content_len: lines.len(),
                history: &self.history,
                history_prefix_rows: prefix,
            };
            let mut output = Vec::new();
            render_frame(
                &mut output,
                &mut self.state,
                lines,
                paint,
                self.has_overlays,
                change,
                RenderMode::Synchronous,
            )
            .unwrap();
            self.process(&output);
            self.state.previous_painted_rows = lines.to_vec();
            self.state.previous_history = self.history.clone();
            self.state.previous_logical_origin = prefix;
            self.state.previous_logical_row_heights = vec![1; lines.len()];
            output
        }

        fn process(&mut self, output: &[u8]) {
            let output = std::str::from_utf8(output).unwrap();
            for (index, chunk) in output.split(PURGE_SCROLLBACK).enumerate() {
                if index > 0 {
                    // vt100 lacks ED3; keep the viewport while discarding its scrollback.
                    let screen = self.parser.screen().state_formatted();
                    let (height, width) = self.parser.screen().size();
                    self.parser = vt100::Parser::new(height, width, SCROLLBACK_CAPACITY);
                    self.parser.process(&screen);
                }
                self.parser.process(chunk.as_bytes());
            }
        }

        fn buffer(&mut self) -> Vec<String> {
            self.parser.screen_mut().set_scrollback(usize::MAX);
            let count = self.parser.screen().scrollback();
            let width = self.parser.screen().size().1;
            let mut rows = Vec::new();
            for offset in (1..=count).rev() {
                self.parser.screen_mut().set_scrollback(offset);
                rows.push(self.parser.screen().rows(0, width).next().unwrap());
            }
            self.parser.screen_mut().set_scrollback(0);
            rows.extend(self.parser.screen().rows(0, width));
            rows
        }

        fn assert_viewport(&self, lines: &[StyledLine]) {
            let (height, width) = self.parser.screen().size();
            let mut expected = lines
                .iter()
                .map(|line| line.text.clone())
                .collect::<Vec<_>>();
            expected.resize(height as usize, String::new());
            assert_eq!(
                self.parser.screen().rows(0, width).collect::<Vec<_>>(),
                expected
            );
            assert_eq!(
                self.parser.screen().cursor_position(),
                (lines.len().saturating_sub(1) as u16, 0)
            );
        }
    }

    fn lines(count: usize) -> Vec<StyledLine> {
        (0..count)
            .map(|row| StyledLine::new(format!("row-{row}"), ThemeColor::Default))
            .collect()
    }

    #[test]
    fn visible_completion_preserves_shell_buffer_and_terminal_anchor() {
        for height in [8_u16, 38, 60] {
            for width in [32, 80] {
                for change in [-3_isize, 0, 1, 5] {
                    let mut terminal = TestTerminal::new(width, height);
                    let previous = lines(height as usize - 2);
                    terminal.paint(&previous, HistoryChange::Unchanged);
                    let mut expected = terminal.buffer();
                    let anchor = expected.iter().position(|row| row == "row-0").unwrap();
                    let mut completed = lines(previous.len().saturating_add_signed(change));
                    completed.last_mut().unwrap().text = "completed".into();
                    let affected_rows = previous.len().max(completed.len());
                    expected.resize(anchor + affected_rows, String::new());
                    for row in 0..affected_rows {
                        expected[anchor + row] = completed
                            .get(row)
                            .map_or_else(String::new, |line| line.text.clone());
                    }
                    terminal.paint(&completed, HistoryChange::Invalidated);
                    assert_eq!(terminal.buffer(), expected);
                    let cursor_row = (height as isize - 1 + change.min(0)) as u16;
                    assert_eq!(terminal.parser.screen().cursor_position(), (cursor_row, 0));
                }
            }
        }
    }

    #[test]
    fn deletion_then_append_and_middle_update_keep_cursor_and_history_stable() {
        let mut terminal = TestTerminal::new(40, 8);
        let previous = lines(8);
        terminal.paint(&previous, HistoryChange::Unchanged);
        let before = terminal.buffer();
        let history_len = before.len() - 8;
        for count in [3, 0, 1, 6] {
            terminal.paint(&previous[..count], HistoryChange::Unchanged);
            terminal.assert_viewport(&previous[..count]);
        }
        let mut updated = previous[..6].to_vec();
        updated[1].text = "updated".into();
        terminal.paint(&updated, HistoryChange::Unchanged);
        terminal.assert_viewport(&updated);
        let after = terminal.buffer();
        assert_eq!(after.len(), before.len());
        assert_eq!(&after[..history_len], &before[..history_len]);
    }

    #[test]
    fn session_replacement_shrink_clears_old_rows_without_corrupting_next_append() {
        for height in [8_u16, 38, 60] {
            let height_rows = height as usize;
            for (previous_rows, frame_start) in [
                (height_rows, 0),
                (height_rows + 16, 0),
                (height_rows + 16, 16),
            ] {
                let previous = lines(previous_rows);
                for replacement_rows in [0, 1, 3] {
                    let mut terminal = TestTerminal::new(80, height);
                    terminal.history =
                        HistorySnapshot::new(vec![previous.clone().into()], Vec::new());
                    terminal.paint(&previous[frame_start..], HistoryChange::Unchanged);
                    let before = terminal.buffer();
                    let requires_replacement = previous_rows > height_rows;
                    let expected_prefix = if requires_replacement {
                        Vec::new()
                    } else {
                        before[..before.len() - height_rows].to_vec()
                    };
                    let mut replacement = (0..replacement_rows)
                        .map(|row| {
                            StyledLine::new(format!("new-session-{row}"), ThemeColor::Default)
                        })
                        .collect::<Vec<_>>();
                    terminal.history =
                        HistorySnapshot::new(vec![replacement.clone().into()], Vec::new());
                    let output = terminal.paint(&replacement, HistoryChange::Invalidated);
                    assert_eq!(
                        String::from_utf8(output)
                            .unwrap()
                            .matches(PURGE_SCROLLBACK)
                            .count(),
                        usize::from(requires_replacement)
                    );
                    terminal.assert_viewport(&replacement);
                    let buffer = terminal.buffer();
                    assert_eq!(buffer.len(), expected_prefix.len() + height_rows);
                    assert_eq!(&buffer[..expected_prefix.len()], expected_prefix);
                    replacement.push(StyledLine::new("new-session-append", ThemeColor::Default));
                    terminal.history =
                        HistorySnapshot::new(vec![replacement.clone().into()], Vec::new());
                    let output = terminal.paint(&replacement, HistoryChange::Unchanged);
                    assert!(
                        !String::from_utf8(output)
                            .unwrap()
                            .contains(PURGE_SCROLLBACK)
                    );
                    terminal.assert_viewport(&replacement);
                    let buffer = terminal.buffer();
                    assert_eq!(buffer.len(), expected_prefix.len() + height_rows);
                    assert_eq!(&buffer[..expected_prefix.len()], expected_prefix);
                }
            }
        }
    }

    #[test]
    fn overlay_closure_restores_frame_and_shell_history() {
        let mut terminal = TestTerminal::new(40, 8);
        let base = lines(8);
        terminal.paint(&base, HistoryChange::Unchanged);
        let before = terminal.buffer();
        let panel = vec![StyledLine::new("permission", ThemeColor::Default)];
        let overlay = Overlay {
            row: 2,
            col: 3,
            lines: &panel,
        };
        let composed = compose_owned_overlays(base.clone(), &[overlay], 39, 8);
        terminal.has_overlays = true;
        terminal.paint(&composed, HistoryChange::Unchanged);
        assert!(terminal.parser.screen().contents().contains("permission"));
        terminal.has_overlays = false;
        terminal.paint(&base, HistoryChange::Unchanged);
        terminal.assert_viewport(&base);
        assert_eq!(terminal.buffer(), before);
    }

    #[test]
    fn purge_adapter_preserves_viewport_and_cursor() {
        let mut terminal = TestTerminal::new(40, 8);
        let viewport = terminal.parser.screen().contents();
        let cursor = terminal.parser.screen().cursor_position();
        assert!(terminal.buffer().len() > 8);
        terminal.process(PURGE_SCROLLBACK.as_bytes());
        assert_eq!(terminal.buffer().len(), 8);
        assert_eq!(terminal.parser.screen().contents(), viewport);
        assert_eq!(terminal.parser.screen().cursor_position(), cursor);
    }

    #[test]
    fn visible_invalidation_with_offscreen_history_does_not_replace() {
        for prefix_rows in [0, 32] {
            let mut terminal = TestTerminal::new(40, 8);
            let previous = lines(40);
            terminal.history = HistorySnapshot::new(vec![previous.clone().into()], Vec::new());
            terminal.paint(&previous[prefix_rows..], HistoryChange::Unchanged);
            let before = terminal.buffer();
            let mut updated = previous.clone();
            updated[39].text = "completed".into();
            terminal.history = HistorySnapshot::new(vec![updated.clone().into()], Vec::new());
            let output = terminal.paint(&updated[prefix_rows..], HistoryChange::Invalidated);
            assert!(
                !String::from_utf8(output)
                    .unwrap()
                    .contains(PURGE_SCROLLBACK)
            );
            let mut expected = before;
            *expected.last_mut().unwrap() = "completed".into();
            assert_eq!(terminal.buffer(), expected);
            assert_eq!(terminal.parser.screen().cursor_position(), (7, 0));
            let output = terminal.paint(&updated[prefix_rows..], HistoryChange::Invalidated);
            assert!(
                !String::from_utf8(output)
                    .unwrap()
                    .contains(PURGE_SCROLLBACK)
            );
            assert_eq!(terminal.buffer(), expected);
        }
    }

    #[test]
    fn advancing_paint_tail_does_not_replace_unchanged_prefix() {
        let mut terminal = TestTerminal::new(40, 8);
        let previous = lines(40);
        terminal.history = HistorySnapshot::new(vec![previous.clone().into()], Vec::new());
        terminal.paint(&previous[32..], HistoryChange::Unchanged);
        let before = terminal.buffer();
        let appended = lines(44);
        terminal.history = HistorySnapshot::new(vec![appended.clone().into()], Vec::new());
        let output = terminal.paint(&appended[36..], HistoryChange::Invalidated);
        assert!(
            !String::from_utf8(output)
                .unwrap()
                .contains(PURGE_SCROLLBACK)
        );
        let mut expected = before;
        expected.extend(appended[40..].iter().map(|line| line.text.clone()));
        assert_eq!(terminal.buffer(), expected);
        terminal.assert_viewport(&appended[36..]);
    }

    #[test]
    fn large_history_append_preserves_scrollback_and_replaces_only_chrome() {
        for appended_rows in [16, 128, 500] {
            let mut terminal = TestTerminal::new(40, 8);
            let previous = lines(40);
            terminal.history = HistorySnapshot::new(vec![previous.clone().into()], Vec::new());
            let chrome = |draft: &str| {
                [draft, "footer"].map(|text| StyledLine::new(text, ThemeColor::Default))
            };
            let mut frame = previous[32..].to_vec();
            frame.extend(chrome("old draft"));
            terminal.paint_at(&frame, 32, HistoryChange::Unchanged);
            let before = terminal.buffer();
            let appended = lines(40 + appended_rows);
            terminal.history = HistorySnapshot::new(vec![appended.clone().into()], Vec::new());
            let origin = appended.len() - 8;
            let mut frame = appended[origin..].to_vec();
            frame.extend(chrome("new draft"));
            let output = terminal.paint_at(&frame, origin, HistoryChange::Unchanged);
            assert!(
                !String::from_utf8(output)
                    .unwrap()
                    .contains(PURGE_SCROLLBACK)
            );
            let mut expected = before[..before.len() - 2].to_vec();
            expected.extend(appended[40..].iter().map(|line| line.text.clone()));
            expected.extend(["new draft".to_string(), "footer".to_string()]);
            assert_eq!(terminal.buffer(), expected);
            let viewport = terminal.parser.screen().contents();
            let output = terminal.paint_at(&frame, origin, HistoryChange::Unchanged);
            assert!(
                !String::from_utf8(output)
                    .unwrap()
                    .contains(PURGE_SCROLLBACK)
            );
            assert_eq!(terminal.parser.screen().contents(), viewport);
            assert_eq!(terminal.buffer(), expected);
        }
    }

    #[test]
    fn large_append_reconciles_visible_mutations_but_replaces_unreachable_changes() {
        for changed_row in [0, 32, 36, 39] {
            let mut terminal = TestTerminal::new(40, 8);
            let previous = lines(40);
            terminal.history = HistorySnapshot::new(vec![previous.clone().into()], Vec::new());
            let editor = StyledLine::new("draft", ThemeColor::Default);
            let mut frame = previous[32..].to_vec();
            frame.push(editor.clone());
            terminal.paint_at(&frame, 32, HistoryChange::Unchanged);
            let before = terminal.buffer();
            let mut updated = lines(100);
            updated[changed_row].text = "changed".into();
            terminal.history = HistorySnapshot::new(
                vec![updated[..48].to_vec().into(), updated[48..].to_vec().into()],
                Vec::new(),
            );
            let mut frame = updated[92..].to_vec();
            frame.push(editor);
            let output = terminal.paint_at(&frame, 92, HistoryChange::Invalidated);
            let replaced = changed_row < 33;
            assert_eq!(
                String::from_utf8(output)
                    .unwrap()
                    .contains(PURGE_SCROLLBACK),
                replaced
            );
            let mut expected = if replaced {
                updated
                    .iter()
                    .map(|line| line.text.clone())
                    .collect::<Vec<_>>()
            } else {
                let mut expected = before[..before.len() - 1].to_vec();
                let anchor = expected.len() - previous.len();
                expected[anchor + changed_row] = "changed".into();
                expected.extend(updated[40..].iter().map(|line| line.text.clone()));
                expected
            };
            expected.push("draft".into());
            assert_eq!(terminal.buffer(), expected);
        }
    }

    #[test]
    fn append_after_overlay_removes_transient_rows_from_history() {
        let mut terminal = TestTerminal::new(40, 8);
        let previous = lines(40);
        terminal.history = HistorySnapshot::new(vec![previous.clone().into()], Vec::new());
        terminal.paint_at(&previous[32..], 32, HistoryChange::Unchanged);
        let mut overlay = previous[32..].to_vec();
        overlay[2].text = "transient panel".into();
        terminal.has_overlays = true;
        terminal.paint_at(&overlay, 32, HistoryChange::Unchanged);
        let appended = lines(100);
        terminal.history = HistorySnapshot::new(vec![appended.clone().into()], Vec::new());
        terminal.has_overlays = false;
        terminal.paint_at(&appended[92..], 92, HistoryChange::Unchanged);
        assert_eq!(
            terminal.buffer(),
            appended
                .iter()
                .map(|line| line.text.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn rechunking_unchanged_history_does_not_replace() {
        for split in [8, 16, 31, 32] {
            let mut terminal = TestTerminal::new(40, 8);
            let history = lines(40);
            terminal.history = HistorySnapshot::new(vec![history.clone().into()], Vec::new());
            terminal.paint(&history[32..], HistoryChange::Unchanged);
            let before = terminal.buffer();
            terminal.history = HistorySnapshot::new(
                vec![
                    history[..split].to_vec().into(),
                    history[split..].to_vec().into(),
                ],
                Vec::new(),
            );
            let output = terminal.paint(&history[32..], HistoryChange::Invalidated);
            assert!(
                !String::from_utf8(output)
                    .unwrap()
                    .contains(PURGE_SCROLLBACK)
            );
            assert_eq!(terminal.buffer(), before);
        }
    }

    #[test]
    fn changed_prefix_replaces_even_when_visible_tail_is_unchanged() {
        let mut terminal = TestTerminal::new(40, 8);
        let mut history = lines(40);
        terminal.history = HistorySnapshot::new(vec![history.clone().into()], Vec::new());
        terminal.paint(&history[32..], HistoryChange::Unchanged);
        history[0].text = "updated prefix".into();
        terminal.history = HistorySnapshot::new(vec![history.clone().into()], Vec::new());
        let output = terminal.paint(&history[32..], HistoryChange::Invalidated);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains(PURGE_SCROLLBACK)
        );
        assert_eq!(
            terminal.buffer(),
            history
                .iter()
                .map(|line| line.text.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn origin_discontinuity_replaces_even_matching_rows() {
        let mut terminal = TestTerminal::new(40, 8);
        let history = lines(40);
        terminal.history = HistorySnapshot::new(vec![history.clone().into()], Vec::new());
        terminal.paint(&history[32..], HistoryChange::Unchanged);
        let output = terminal.paint(&history[32..], HistoryChange::Discontinuous);
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains(PURGE_SCROLLBACK)
        );
        assert_eq!(
            terminal.buffer(),
            history
                .iter()
                .map(|line| line.text.clone())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn geometry_changes_replace_once_then_allow_incremental_append() {
        for (height, width) in [(6, 40), (12, 40), (8, 32), (8, 60)] {
            let mut terminal = TestTerminal::new(40, 8);
            terminal.paint(&lines(4), HistoryChange::Unchanged);
            terminal.parser.screen_mut().set_size(height, width);
            let output = terminal.paint(&lines(4), HistoryChange::Unchanged);
            assert!(
                String::from_utf8(output)
                    .unwrap()
                    .contains(PURGE_SCROLLBACK)
            );
            terminal.assert_viewport(&lines(4));
            let output = terminal.paint(&lines(5), HistoryChange::Unchanged);
            assert!(
                !String::from_utf8(output)
                    .unwrap()
                    .contains(PURGE_SCROLLBACK)
            );
            terminal.assert_viewport(&lines(5));
        }
    }

    #[test]
    fn clear_on_shrink_controls_optional_replacement() {
        for clear_on_shrink in [false, true] {
            for has_overlays in [false, true] {
                let mut terminal = TestTerminal::new(40, 8);
                terminal.state.clear_on_shrink = clear_on_shrink;
                terminal.has_overlays = has_overlays;
                terminal.paint(&lines(8), HistoryChange::Unchanged);
                let output = terminal.paint(&lines(3), HistoryChange::Unchanged);
                assert_eq!(
                    String::from_utf8(output)
                        .unwrap()
                        .contains(PURGE_SCROLLBACK),
                    clear_on_shrink && !has_overlays
                );
                terminal.assert_viewport(&lines(3));
                let output = terminal.paint(&lines(4), HistoryChange::Unchanged);
                assert!(
                    !String::from_utf8(output)
                        .unwrap()
                        .contains(PURGE_SCROLLBACK)
                );
                terminal.assert_viewport(&lines(4));
            }
        }
    }

    #[test]
    fn offscreen_history_replacement_replays_once_and_resets_cursor() {
        let mut terminal = TestTerminal::new(40, 8);
        terminal.history = HistorySnapshot::new(vec![lines(40).into()], Vec::new());
        let output = terminal.paint(&lines(40)[32..], HistoryChange::Invalidated);
        assert!(
            !String::from_utf8(output)
                .unwrap()
                .contains(PURGE_SCROLLBACK)
        );
        let retained = lines(20);
        terminal.history = HistorySnapshot::new(vec![retained.clone().into()], Vec::new());
        terminal.paint(&retained[12..], HistoryChange::Invalidated);
        let expected = retained
            .iter()
            .map(|line| line.text.clone())
            .collect::<Vec<_>>();
        assert_eq!(terminal.buffer(), expected);
        assert_eq!(terminal.parser.screen().cursor_position(), (7, 0));
        let output = terminal.paint(&retained[12..], HistoryChange::Invalidated);
        assert!(
            !String::from_utf8(output)
                .unwrap()
                .contains(PURGE_SCROLLBACK)
        );
        assert_eq!(terminal.buffer(), expected);
    }
}

#[cfg(test)]
mod image_tests {
    use super::super::frame::prepare_image_lines;
    use super::super::{Frame, TuiRenderer, image_line};
    use super::*;

    #[test]
    fn cell_resize_repaints_images_only() {
        const PURGE_SCROLLBACK: &str = "\x1b[3J";
        let text = StyledLine::new("text", ThemeColor::Default);
        for (retained, live) in [(text.clone(), text), (image_line(), image_line())] {
            let retained_id = retained.image.as_ref().map(|image| image.id());
            let live_id = live.image.as_ref().map(|image| image.id());
            let mut renderer =
                TuiRenderer::default().with_image_protocol(Some(ImageProtocol::Kitty));
            renderer.set_history(HistorySnapshot::new(
                vec![vec![retained].into()],
                retained_id.into_iter().collect(),
            ));
            let mut paint = |pixels| {
                renderer.update_cell_pixels(pixels);
                let mut output = Vec::new();
                renderer
                    .paint_frame_step(
                        &mut output,
                        Frame {
                            lines: vec![live.clone()],
                            cursor: None,
                            logical_origin: 1,
                        },
                        &[],
                        60,
                        32,
                        RenderMode::Synchronous,
                    )
                    .unwrap();
                String::from_utf8(output).unwrap()
            };
            let initial = paint((9.0, 18.0));
            let unchanged = paint((9.0, 18.0));
            assert!(!unchanged.contains(PURGE_SCROLLBACK));
            assert!(!unchanged.contains(",c=60,r=30,"));
            let resized = paint((10.0, 25.0));
            assert_eq!(resized.contains(PURGE_SCROLLBACK), retained_id.is_some());
            if let (Some(retained_id), Some(live_id)) = (retained_id, live_id) {
                for id in [retained_id, live_id] {
                    assert!(initial.contains(&format!(",c=60,r=30,i={id};")));
                    assert!(resized.contains(&format!(",c=60,r=24,i={id};")));
                }
            } else {
                assert!(initial.contains("text"));
            }
        }
    }

    #[test]
    fn image_replacement_keeps_the_synchronous_path() {
        let mut renderer = TuiRenderer::default().with_image_protocol(Some(ImageProtocol::Kitty));
        renderer.recovery_needed = true;
        let mut output = Vec::new();
        let progress = renderer
            .paint_frame_step(
                &mut output,
                Frame {
                    lines: vec![image_line(), StyledLine::new("editor", ThemeColor::Default)],
                    cursor: Some(Cursor { row: 1, col: 0 }),
                    logical_origin: 0,
                },
                &[],
                60,
                8,
                RenderMode::Cooperative,
            )
            .unwrap();
        assert_eq!(progress, RenderProgress::Complete);
        assert!(renderer.pending_replay.is_none());
        assert!(String::from_utf8_lossy(&output).contains("\x1b_Ga=T"));
        assert!(!String::from_utf8_lossy(&output).contains(SET_REPLAY_REGION));
    }

    #[test]
    fn kitty_image_footprint_is_cleared_then_painted_atomically() {
        let (lines, _) = prepare_image_lines(
            &[image_line()],
            60,
            Some(ImageProtocol::Kitty),
            Cursor { row: 0, col: 0 },
        );
        let mut output = Vec::new();

        write_lines(
            &mut output,
            &lines,
            0,
            lines.len() - 1,
            &Theme::default(),
            Some(ImageProtocol::Kitty),
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();

        let size = lines[0]
            .image
            .as_ref()
            .unwrap()
            .cell_size(60, Some(ImageProtocol::Kitty), None);
        assert_eq!(lines.len(), usize::from(size.rows));
        if size.rows > 1 {
            assert!(output.contains(&format!("\x1b[{}A", size.rows - 1)));
            assert!(output.contains(&format!("\x1b[{}B", size.rows - 1)));
        }
        assert!(output.contains(&format!(
            "\x1b_Ga=T,f=100,q=2,C=1,c={},r={}",
            size.columns, size.rows
        )));
    }

    #[test]
    fn visible_preview_does_not_emit_a_clipped_image() {
        let (lines, cursor) = prepare_image_lines(
            &[image_line(), StyledLine::new("editor", ThemeColor::Default)],
            60,
            Some(ImageProtocol::Kitty),
            Cursor { row: 1, col: 0 },
        );
        let theme = Theme::default();
        let history = HistorySnapshot::default();
        let paint = PaintContext {
            width: 60,
            height: 1,
            cursor,
            show_cursor: true,
            theme: &theme,
            image_protocol: Some(ImageProtocol::Kitty),
            cell_pixels: None,
            content_len: lines.len(),
            history: &history,
            history_prefix_rows: 0,
        };
        let mut output = Vec::new();
        full_render(
            &mut output,
            &mut RenderState::default(),
            &lines,
            paint,
            true,
        )
        .unwrap();
        let output = String::from_utf8(output).unwrap();
        let (visible, replacement) = output.split_once("\x1b[?2026l\x1b[?2026h").unwrap();
        assert!(visible.contains("editor"));
        assert!(!visible.contains("\x1b_G"));
        assert!(replacement.contains("\x1b_Ga=T"));
    }
}

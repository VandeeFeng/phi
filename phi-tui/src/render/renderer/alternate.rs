use std::io::{self, Write};

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::queue;
use crossterm::style::{Attribute, SetAttribute};
use crossterm::terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate};

use crate::{Cursor, Frame, OverlayLayer, RenderArea, StyledLine, Theme, render_overlay_layers};

use super::{OUTPUT_BUFFER_BYTES, compose_owned_overlays, write_line};

#[derive(Default)]
pub(crate) struct AlternateRenderer {
    previous: Option<Viewport>,
}

struct Viewport {
    size: (u16, u16),
    theme: Theme,
    lines: Vec<StyledLine>,
    cursor: Option<Cursor>,
}

impl AlternateRenderer {
    pub(crate) fn viewport_area(area: RenderArea, (columns, rows): (u16, u16)) -> RenderArea {
        let rows = usize::from(rows);
        RenderArea {
            // Reserve the rightmost column to avoid terminal autowrap.
            width: area.width.min(columns.saturating_sub(1)),
            height: Some(area.height.unwrap_or(rows).min(rows)),
        }
    }

    pub(crate) fn render(
        &mut self,
        size: (u16, u16),
        area: RenderArea,
        frame: Frame,
        overlays: &[OverlayLayer],
        theme: &Theme,
    ) -> anyhow::Result<()> {
        let stdout = io::stdout();
        let mut output = io::BufWriter::with_capacity(OUTPUT_BUFFER_BYTES, stdout.lock());
        self.paint(&mut output, size, area, frame, overlays, theme)
    }

    fn paint(
        &mut self,
        output: &mut impl Write,
        size: (u16, u16),
        area: RenderArea,
        Frame {
            mut lines, cursor, ..
        }: Frame,
        layers: &[OverlayLayer],
        theme: &Theme,
    ) -> anyhow::Result<()> {
        let area = Self::viewport_area(area, size);
        let width = area.width;
        let height = area.height.unwrap_or_default();
        lines.truncate(height);
        for line in &mut lines {
            if let Some(image) = line.image.take() {
                line.text.push_str(&image.fallback());
                line.segments.clear();
                line.fit_mut(width);
            } else if crate::text::display_width(&line.text) > usize::from(width) {
                line.fit_mut(width);
            }
        }
        if !layers.is_empty() {
            let mut overlays = render_overlay_layers(layers, width, height);
            for overlay in &mut overlays {
                // A fullscreen frame starts at the top, unlike the primary paint tail.
                overlay.lines =
                    &overlay.lines[..overlay.lines.len().min(height.saturating_sub(overlay.row))];
            }
            if overlays.iter().any(|overlay| !overlay.lines.is_empty()) {
                lines = compose_owned_overlays(lines, &overlays, width, height);
            }
        }
        let cursor = cursor.filter(|cursor| cursor.row < height && cursor.col < width);

        // A partial write makes the old viewport unsafe to diff against.
        let previous = self
            .previous
            .take()
            .filter(|frame| frame.size == size && &frame.theme == theme);
        if let Some(frame) = &previous
            && frame.lines == lines
            && frame.cursor == cursor
        {
            self.previous = previous;
            return Ok(());
        }
        let old_lines = previous.as_ref().map(|frame| frame.lines.as_slice());
        let row_count = lines.len().max(old_lines.map_or(0, |old| old.len()));
        let result = (|| -> anyhow::Result<()> {
            queue!(output, BeginSynchronizedUpdate)?;
            if old_lines.is_none()
                || (cursor.is_none()
                    && previous
                        .as_ref()
                        .is_some_and(|frame| frame.cursor.is_some()))
            {
                queue!(output, Hide)?;
            }
            if old_lines.is_none() {
                queue!(
                    output,
                    SetAttribute(Attribute::Reset),
                    Clear(ClearType::All)
                )?;
            }
            for row in 0..row_count {
                let line = lines.get(row);
                if old_lines.is_some_and(|old| old.get(row) == line) {
                    continue;
                }
                queue!(output, MoveTo(0, row as u16))?;
                if old_lines.is_some() {
                    queue!(output, Clear(ClearType::CurrentLine))?;
                }
                if let Some(line) = line {
                    write_line(output, line, theme, None)?;
                }
            }
            // Row painting moves the hardware cursor even if its logical position is unchanged.
            if let Some(cursor) = cursor {
                queue!(output, MoveTo(cursor.col, cursor.row as u16), Show)?;
            }
            Ok(())
        })();
        let finish = queue!(output, EndSynchronizedUpdate).and_then(|()| output.flush());
        result.and(finish.map_err(Into::into))?;
        self.previous = Some(Viewport {
            size,
            theme: previous.map_or_else(|| theme.clone(), |frame| frame.theme),
            lines,
            cursor,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ThemeColor;

    fn frame<const N: usize>(text: [&str; N]) -> Frame {
        Frame {
            lines: text
                .map(|text| StyledLine::new(text, ThemeColor::Default))
                .to_vec(),
            ..Frame::default()
        }
    }

    #[test]
    fn alternate_clips_to_screen_without_purging_scrollback() {
        let mut bytes = Vec::new();
        AlternateRenderer::default()
            .paint(
                &mut bytes,
                (5, 2),
                RenderArea::width(10),
                frame(["abcdef", "second", "offscreen"]),
                &[],
                &Theme::default(),
            )
            .unwrap();
        let output = String::from_utf8(bytes).unwrap();
        assert!(output.contains("\x1b[2J"));
        assert!(!output.contains("\x1b[3J"));
        assert!(output.contains("\x1b[1;1H") && output.contains("\x1b[2;1H"));
        assert!(output.contains("abcd") && output.contains("seco"));
        assert!(!output.contains("abcdef") && !output.contains("offscreen"));
        assert!(output.ends_with("\x1b[?2026l"));
    }

    #[test]
    fn alternate_updates_changed_rows_and_clears_removed_rows() {
        let mut renderer = AlternateRenderer::default();
        let mut bytes = Vec::new();
        let theme = Theme::default();
        renderer
            .paint(
                &mut bytes,
                (10, 4),
                RenderArea::width(9),
                frame(["stay", "long", "gone"]),
                &[],
                &theme,
            )
            .unwrap();
        bytes.clear();

        renderer
            .paint(
                &mut bytes,
                (10, 4),
                RenderArea::width(9),
                frame(["stay", "a"]),
                &[],
                &theme,
            )
            .unwrap();
        let output = std::str::from_utf8(&bytes).unwrap();
        assert!(!output.contains("\x1b[2J") && !output.contains("\x1b[1;1H"));
        assert!(output.contains("\x1b[2;1H\x1b[2K") && output.contains("\x1b[3;1H\x1b[2K"));
        bytes.clear();

        renderer
            .paint(
                &mut bytes,
                (10, 4),
                RenderArea::width(9),
                frame(["stay", "a"]),
                &[],
                &theme,
            )
            .unwrap();
        assert!(bytes.is_empty());

        renderer
            .paint(
                &mut bytes,
                (10, 5),
                RenderArea::width(9),
                frame(["stay", "a"]),
                &[],
                &theme,
            )
            .unwrap();
        assert!(std::str::from_utf8(&bytes).unwrap().contains("\x1b[2J"));
    }

    #[test]
    fn fullscreen_clips_root_before_composing_viewport_overlays() {
        let mut renderer = AlternateRenderer::default();
        let mut bytes = Vec::new();
        let theme = Theme::default();
        let area = RenderArea {
            width: 9,
            height: Some(2),
        };
        let root = frame(["abcde", "second", "offscreen"]);
        let layer = OverlayLayer {
            lines: frame(["XY", "clipped", "also clipped"]).lines,
            options: crate::OverlayOptions {
                width: Some(crate::OverlaySize::Cells(2)),
                row: Some(crate::OverlaySize::Cells(0)),
                col: Some(crate::OverlaySize::Cells(1)),
                max_height: Some(crate::OverlaySize::Cells(1)),
                ..crate::OverlayOptions::default()
            },
        };
        renderer
            .paint(&mut bytes, (10, 4), area, root.clone(), &[layer], &theme)
            .unwrap();
        let mut terminal = vt100::Parser::new(4, 10, 0);
        terminal.process(&bytes);
        // Overlay composition pads the row to the viewport width.
        let contents = terminal.screen().contents();
        assert!(contents.lines().map(str::trim_end).eq(["aXYde", "second"]));

        bytes.clear();
        renderer
            .paint(&mut bytes, (10, 4), area, root, &[], &theme)
            .unwrap();
        terminal.process(&bytes);
        assert_eq!(terminal.screen().contents(), "abcde\nsecond");
    }

    #[test]
    fn fullscreen_diffs_cursor_and_restores_it_after_changed_rows() {
        let mut renderer = AlternateRenderer::default();
        let mut bytes = Vec::new();
        let theme = Theme::default();
        let area = RenderArea {
            width: 9,
            height: Some(2),
        };
        let mut viewport = frame(["root", "second"]);
        viewport.cursor = Some(Cursor { row: 0, col: 1 });
        renderer
            .paint(&mut bytes, (10, 4), area, viewport.clone(), &[], &theme)
            .unwrap();
        assert!(bytes.ends_with(b"\x1b[1;2H\x1b[?25h\x1b[?2026l"));

        bytes.clear();
        viewport.cursor = Some(Cursor { row: 0, col: 2 });
        renderer
            .paint(&mut bytes, (10, 4), area, viewport.clone(), &[], &theme)
            .unwrap();
        assert_eq!(
            bytes.as_slice(),
            b"\x1b[?2026h\x1b[1;3H\x1b[?25h\x1b[?2026l"
        );

        bytes.clear();
        viewport.lines[1].text = "changed".into();
        renderer
            .paint(&mut bytes, (10, 4), area, viewport.clone(), &[], &theme)
            .unwrap();
        assert!(bytes.ends_with(b"\x1b[1;3H\x1b[?25h\x1b[?2026l"));

        bytes.clear();
        renderer
            .paint(&mut bytes, (10, 4), area, viewport.clone(), &[], &theme)
            .unwrap();
        assert!(bytes.is_empty());

        viewport.cursor = Some(Cursor { row: 2, col: 0 });
        renderer
            .paint(&mut bytes, (10, 4), area, viewport, &[], &theme)
            .unwrap();
        assert_eq!(bytes.as_slice(), b"\x1b[?2026h\x1b[?25l\x1b[?2026l");
    }

    #[test]
    fn alternate_repaints_after_failed_flush() {
        struct FailFlush;

        impl Write for FailFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("flush failed"))
            }
        }

        let mut renderer = AlternateRenderer::default();
        let mut bytes = Vec::new();
        let theme = Theme::default();
        renderer
            .paint(
                &mut bytes,
                (10, 4),
                RenderArea::width(9),
                frame(["old"]),
                &[],
                &theme,
            )
            .unwrap();
        assert!(
            renderer
                .paint(
                    &mut FailFlush,
                    (10, 4),
                    RenderArea::width(9),
                    frame(["new"]),
                    &[],
                    &theme
                )
                .is_err()
        );
        bytes.clear();

        renderer
            .paint(
                &mut bytes,
                (10, 4),
                RenderArea::width(9),
                frame(["old"]),
                &[],
                &theme,
            )
            .unwrap();
        assert!(std::str::from_utf8(&bytes).unwrap().contains("\x1b[2J"));
    }
}

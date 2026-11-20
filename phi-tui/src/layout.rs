use crate::{Cursor, Frame, StyledLine};

#[derive(Debug, Clone, Default)]
pub struct CodingFrame {
    pub transcript: Vec<StyledLine>,
    pub status: Vec<StyledLine>,
    pub editor: Vec<StyledLine>,
    pub menu: Vec<StyledLine>,
    pub footer: Vec<StyledLine>,
    pub editor_cursor: Option<Cursor>,
    pub transcript_origin: usize,
    pub menu_cursor: Option<Cursor>,
}

impl CodingFrame {
    /// Transcript rows must already be fitted to `width`, as returned by `TranscriptTail`.
    pub fn compose(mut self, width: u16) -> Frame {
        self.fit_chrome(width);
        let mut lines = Vec::new();
        lines.extend(self.transcript);
        lines.extend(self.status);
        let editor_row = lines.len();
        lines.extend(self.editor);
        let menu_row = lines.len();
        lines.extend(self.menu);
        lines.extend(self.footer);

        let cursor = self
            .menu_cursor
            .map(|cursor| Cursor {
                row: menu_row + cursor.row,
                col: cursor.col,
            })
            .or_else(|| {
                self.editor_cursor.map(|cursor| Cursor {
                    row: editor_row + cursor.row,
                    col: cursor.col,
                })
            });

        Frame {
            lines,
            cursor,
            logical_origin: self.transcript_origin,
        }
    }

    fn fit_chrome(&mut self, width: u16) {
        for line in self
            .status
            .iter_mut()
            .chain(self.editor.iter_mut())
            .chain(self.menu.iter_mut())
            .chain(self.footer.iter_mut())
        {
            line.fit_mut(width);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ThemeColor;

    fn line(text: &str) -> StyledLine {
        StyledLine::new(text, ThemeColor::Default)
    }

    #[test]
    fn regions_preserve_local_cursors_and_fit_width() {
        for transcript_rows in 0..=3 {
            for status_rows in 0..=3 {
                for width in 0..=20 {
                    for menu_cursor in [None, Some(Cursor { row: 1, col: 0 })] {
                        let frame = CodingFrame {
                            transcript: vec![line("history").fit(width); transcript_rows],
                            status: vec![line("status"); status_rows],
                            editor: vec![line("editor"); 2],
                            menu: vec![line("menu"); 2],
                            footer: vec![line("footer")],
                            editor_cursor: Some(Cursor { row: 1, col: 0 }),
                            menu_cursor,
                            transcript_origin: 42,
                        }
                        .compose(width);
                        let editor_row = transcript_rows + status_rows;
                        let expected_row = editor_row + if menu_cursor.is_some() { 3 } else { 1 };
                        assert_eq!(
                            frame.cursor,
                            Some(Cursor {
                                row: expected_row,
                                col: 0
                            })
                        );
                        assert_eq!(frame.logical_origin, 42);
                        assert_eq!(frame.lines.len(), 5 + transcript_rows + status_rows);
                        assert!(frame.lines.iter().all(|line| {
                            crate::text::display_width(&line.text) <= usize::from(width)
                        }));
                    }
                }
            }
        }
    }

    #[test]
    fn fitted_transcript_preserves_lines_and_chrome_layout() {
        let image = crate::TerminalImage::from_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
            "image/png",
        )
        .unwrap();
        for width in [0, 1, 4, 24, 80] {
            for menu_cursor in [None, Some(Cursor { row: 0, col: 0 })] {
                let mut coding = CodingFrame {
                    transcript: vec![
                        line("history 中文 e\u{301}"),
                        StyledLine::rich_segments([crate::StyledSegment::new(
                            "linked history",
                            ThemeColor::Success,
                        )
                        .with_link_uri(Some("https://example.com".into()))]),
                        StyledLine::image(image.clone()),
                    ],
                    status: vec![line("status wider than a narrow terminal")],
                    editor: vec![line("editor 中文")],
                    menu: vec![line("menu")],
                    footer: vec![line("footer")],
                    editor_cursor: Some(Cursor { row: 0, col: 1 }),
                    transcript_origin: 42,
                    menu_cursor,
                };
                for line in &mut coding.transcript {
                    line.fit_mut(width);
                }
                let mut expected_lines = coding.transcript.clone();
                expected_lines.extend(
                    coding
                        .status
                        .iter()
                        .chain(&coding.editor)
                        .chain(&coding.menu)
                        .chain(&coding.footer)
                        .cloned()
                        .map(|line| line.fit(width)),
                );
                let composed = coding.compose(width);
                assert_eq!(composed.lines, expected_lines);
                assert_eq!(
                    composed.cursor,
                    Some(Cursor {
                        row: if menu_cursor.is_some() { 5 } else { 4 },
                        col: if menu_cursor.is_some() { 0 } else { 1 },
                    })
                );
                assert_eq!(composed.logical_origin, 42);
            }
        }
    }

    #[test]
    fn keeps_full_transcript_and_offsets_editor_cursor() {
        let frame = CodingFrame {
            transcript: vec![
                line("one").fit(20),
                line("two").fit(20),
                line("three").fit(20),
            ],
            status: vec![line("status")],
            editor: vec![line("editor")],
            editor_cursor: Some(Cursor { row: 0, col: 3 }),
            footer: vec![line("footer")],
            ..Default::default()
        }
        .compose(20);

        assert_eq!(
            frame
                .lines
                .iter()
                .map(|line| line.text.trim_end())
                .collect::<Vec<_>>(),
            vec!["one", "two", "three", "status", "editor", "footer"]
        );
        assert_eq!(frame.cursor, Some(Cursor { row: 4, col: 3 }));
    }
}

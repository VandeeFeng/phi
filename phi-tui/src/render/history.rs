use std::{cell::OnceCell, sync::Arc};

use unicode_segmentation::UnicodeSegmentation;

use crate::StyledLine;

const GHOSTTY_REFERENCE_BYTES: usize = 10_000_000;
const HISTORY_CAPACITY_PERCENT: usize = 80;
// Ghostty v1.3.0 cells/rows are u64; the other costs are conservative reservations.
const CELL_BYTES: usize = 8;
const ROW_BYTES: usize = 8;
const STYLE_ALLOWANCE_BYTES: usize = 64;
const GRAPHEME_METADATA_BYTES: usize = 32;
const CODEPOINT_BYTES: usize = 4;
const GRAPHEME_CHUNK_CODEPOINTS: usize = 4;
const ALLOCATION_ALLOWANCE_FACTOR: usize = 2;
const EVICTION_RESERVE_PERCENT: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryBudget {
    pub terminal_bytes: usize,
    pub resident_bytes: usize,
    pub image_bytes: usize,
}

impl Default for HistoryBudget {
    fn default() -> Self {
        Self {
            terminal_bytes: GHOSTTY_REFERENCE_BYTES * HISTORY_CAPACITY_PERCENT / 100,
            resident_bytes: 8 * 1024 * 1024,
            image_bytes: 8 * 1024 * 1024,
        }
    }
}

impl HistoryBudget {
    pub(crate) fn fits(self, footprint: HistoryFootprint) -> bool {
        footprint.terminal_bytes <= self.terminal_bytes
            && footprint.resident_bytes <= self.resident_bytes
            && footprint.image_bytes <= self.image_bytes
    }

    pub(crate) fn eviction_target(self) -> Self {
        let retain = |bytes: usize| bytes.saturating_sub(bytes / 100 * EVICTION_RESERVE_PERCENT);
        Self {
            terminal_bytes: retain(self.terminal_bytes),
            resident_bytes: retain(self.resident_bytes),
            image_bytes: retain(self.image_bytes),
        }
    }

    pub(crate) fn measurement_rows(self, width: u16) -> usize {
        self.terminal_bytes / minimum_row_bytes(width).max(1)
    }
}

/// Reservations for the retained window, not measurements of terminal or process RSS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryFootprint {
    pub terminal_bytes: usize,
    pub resident_bytes: usize,
    pub image_bytes: usize,
}

impl HistoryFootprint {
    pub(crate) fn add(self, other: Self) -> Self {
        Self {
            terminal_bytes: self.terminal_bytes.saturating_add(other.terminal_bytes),
            resident_bytes: self.resident_bytes.saturating_add(other.resident_bytes),
            image_bytes: self.image_bytes.saturating_add(other.image_bytes),
        }
    }

    pub(crate) fn subtract(self, other: Self) -> Self {
        Self {
            terminal_bytes: self.terminal_bytes.saturating_sub(other.terminal_bytes),
            resident_bytes: self.resident_bytes.saturating_sub(other.resident_bytes),
            image_bytes: self.image_bytes.saturating_sub(other.image_bytes),
        }
    }

    pub(crate) fn maximum(self, other: Self) -> Self {
        Self {
            terminal_bytes: self.terminal_bytes.max(other.terminal_bytes),
            resident_bytes: self.resident_bytes.max(other.resident_bytes),
            image_bytes: self.image_bytes.max(other.image_bytes),
        }
    }
}

/// Immutable retained history; cloning a frame shares payloads rather than copying them.
#[derive(Debug, Clone, Default)]
pub struct HistorySnapshot {
    chunks: Arc<[Arc<[StyledLine]>]>,
    chunk_ends: Arc<[usize]>,
    image_ids: Arc<[u32]>,
}

impl HistorySnapshot {
    pub(crate) fn new(chunks: Vec<Arc<[StyledLine]>>, image_ids: Vec<u32>) -> Self {
        let mut rows = 0;
        let chunk_ends = chunks
            .iter()
            .map(|chunk| {
                rows += chunk.len();
                rows
            })
            .collect();
        Self {
            chunks: chunks.into(),
            chunk_ends,
            image_ids: image_ids.into(),
        }
    }

    pub(crate) fn image_ids(&self) -> &[u32] {
        &self.image_ids
    }

    pub(crate) fn chunks(&self) -> &[Arc<[StyledLine]>] {
        &self.chunks
    }

    pub(crate) fn rows(&self) -> usize {
        self.chunk_ends.last().copied().unwrap_or(0)
    }

    pub(crate) fn row_chunks(
        &self,
        mut start: usize,
        mut count: usize,
    ) -> impl Iterator<Item = &[StyledLine]> {
        let index = self.chunk_ends.partition_point(|&end| end <= start);
        let mut chunks = self.chunks[index..].iter();
        if index > 0 {
            start -= self.chunk_ends[index - 1];
        }
        std::iter::from_fn(move || {
            while count != 0 {
                let chunk = chunks.next()?;
                if start >= chunk.len() {
                    start -= chunk.len();
                    continue;
                }
                let take = count.min(chunk.len() - start);
                let rows = &chunk[start..start + take];
                count -= take;
                start = 0;
                return Some(rows);
            }
            None
        })
    }

    pub(crate) fn tail(&self, row_budget: usize) -> Vec<StyledLine> {
        let mut lines = self
            .chunks
            .iter()
            .rev()
            .flat_map(|chunk| chunk.iter().rev())
            .take(row_budget)
            .cloned()
            .collect::<Vec<_>>();
        lines.reverse();
        lines
    }
}

pub(crate) fn minimum_row_bytes(width: u16) -> usize {
    (usize::from(width) * CELL_BYTES + ROW_BYTES) * ALLOCATION_ALLOWANCE_FACTOR
}

pub(crate) struct HistoryMeasure {
    width: u16,
    cell_pixels: OnceCell<(f64, f64)>,
}

impl HistoryMeasure {
    pub(crate) fn new(width: u16) -> Self {
        Self {
            width,
            cell_pixels: OnceCell::new(),
        }
    }

    pub(crate) fn line(&self, line: &StyledLine) -> HistoryFootprint {
        let styles = line
            .segments
            .len()
            .max(1)
            .saturating_mul(STYLE_ALLOWANCE_BYTES);
        let graphemes = if line.text.bytes().all(|byte| (b' '..=b'~').contains(&byte)) {
            0
        } else {
            line.text.graphemes(true).map(grapheme_bytes).sum::<usize>()
        };
        let (rows, image_bytes) = self.image_footprint(line);
        let terminal_bytes = minimum_row_bytes(self.width)
            .saturating_mul(rows)
            .saturating_add((styles + graphemes).saturating_mul(ALLOCATION_ALLOWANCE_FACTOR));
        HistoryFootprint {
            terminal_bytes,
            resident_bytes: resident_line_bytes(line),
            image_bytes,
        }
    }

    fn image_footprint(&self, line: &StyledLine) -> (usize, usize) {
        let Some(image) = &line.image else {
            return (1, 0);
        };
        let available = self
            .width
            .saturating_sub(crate::text::display_width(&line.text) as u16)
            .max(1);
        let (columns, rows) = image.dimensions();
        let decoded = (columns as usize)
            .saturating_mul(rows as usize)
            .saturating_mul(4);
        let cell_pixels = *self.cell_pixels.get_or_init(super::image::read_cell_pixels);
        (
            // Without Kitty rounding, this reserves at least as many rows as either protocol uses.
            usize::from(image.cell_size(available, None, Some(cell_pixels)).rows),
            decoded.saturating_add(image.encoded_len()),
        )
    }
}

fn grapheme_bytes(grapheme: &str) -> usize {
    let codepoints = grapheme.chars().count();
    if codepoints <= 1 {
        return 0;
    }
    codepoints.div_ceil(GRAPHEME_CHUNK_CODEPOINTS) * GRAPHEME_CHUNK_CODEPOINTS * CODEPOINT_BYTES
        + GRAPHEME_METADATA_BYTES
}

pub(crate) fn resident_lines_bytes(lines: &[StyledLine]) -> usize {
    lines.iter().map(resident_line_bytes).sum()
}

fn resident_line_bytes(line: &StyledLine) -> usize {
    std::mem::size_of::<StyledLine>()
        + line.text.capacity()
        + line.segments.capacity() * std::mem::size_of::<crate::StyledSegment>()
        + line
            .segments
            .iter()
            .map(|segment| segment.heap_capacity())
            .sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StyledSegment, ThemeColor};

    #[test]
    fn history_uses_one_geometry_for_new_image_rows() {
        let measure = HistoryMeasure::new(80);
        let text = measure.line(&StyledLine::new("text", ThemeColor::Default));
        assert!(measure.cell_pixels.get().is_none());

        let image = crate::TerminalImage::from_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
            "image/png",
        ).unwrap();
        measure.cell_pixels.set((10.0, 25.0)).unwrap();
        for (columns, rows) in [(20, 8), (40, 16), (60, 24)] {
            let line = StyledLine::image(image.clone().with_max_size(columns, None));
            let measured = measure.line(&line);
            assert_eq!(
                measured.terminal_bytes - text.terminal_bytes,
                (rows - 1) * minimum_row_bytes(80)
            );
            assert_eq!(measured.image_bytes, 4 + image.encoded_len());
        }
    }

    #[test]
    fn default_budget_is_eighty_percent_of_ghostty_1_3() {
        assert_eq!(HistoryBudget::default().terminal_bytes, 8_000_000);
        assert_eq!(
            HistoryBudget::default().eviction_target().terminal_bytes,
            7_200_000
        );
    }

    #[test]
    fn equal_row_counts_have_different_capacity_costs() {
        let plain = StyledLine::new("abc", ThemeColor::Default);
        let complex = StyledLine::new("a\u{301}b\u{301}c\u{301}", ThemeColor::Default);
        let styled = StyledLine::segments([("a", ThemeColor::Success), ("bc", ThemeColor::Error)]);
        let measure = HistoryMeasure::new(80);
        let plain_bytes = measure.line(&plain).terminal_bytes;
        assert!(measure.line(&complex).terminal_bytes > plain_bytes);
        assert!(measure.line(&styled).terminal_bytes > plain_bytes);
        assert!(HistoryMeasure::new(160).line(&plain).terminal_bytes > plain_bytes);
    }

    #[test]
    fn footprint_matches_grapheme_reference() {
        let fragments = [
            "",
            "plain text",
            "\r",
            "\n",
            "\r\n",
            "\t",
            "\0",
            "\x1b[31m",
            "中文",
            "e\u{301}",
            "👩‍💻",
            "🇨🇳",
            "\u{600}a",
        ];
        let ascii = (0..=127).map(char::from).collect::<String>();
        let texts = fragments
            .iter()
            .flat_map(|left| fragments.iter().map(move |right| format!("{left}{right}")))
            .chain((0..=127).map(|byte| format!("{ascii}{}\r\n", char::from(byte))))
            .chain((b' '..=b'~').map(|byte| char::from(byte).to_string().repeat(120)));
        for text in texts {
            let lines = [
                StyledLine::new(text.clone(), ThemeColor::Default),
                StyledLine::segments([
                    (text.as_str(), ThemeColor::Success),
                    (" tail", ThemeColor::Error),
                ]),
            ];
            for line in lines {
                for width in [1, 80, 120] {
                    let graphemes = line.text.graphemes(true).map(grapheme_bytes).sum::<usize>();
                    let styles = line.segments.len().max(1) * STYLE_ALLOWANCE_BYTES;
                    assert_eq!(
                        HistoryMeasure::new(width).line(&line),
                        HistoryFootprint {
                            terminal_bytes: minimum_row_bytes(width)
                                + (styles + graphemes) * ALLOCATION_ALLOWANCE_FACTOR,
                            resident_bytes: resident_line_bytes(&line),
                            image_bytes: 0,
                        },
                        "text={text:?}, width={width}"
                    );
                }
            }
        }
    }

    #[test]
    fn linked_segment_destination_counts_toward_resident_bytes() {
        let plain = StyledLine::rich_segments([StyledSegment::new("label", ThemeColor::Default)]);
        let linked = StyledLine::rich_segments([StyledSegment::new("label", ThemeColor::Default)
            .with_link_uri(Some("https://example.com/destination".to_string()))]);

        let measure = HistoryMeasure::new(80);
        assert!(measure.line(&linked).resident_bytes > measure.line(&plain).resident_bytes);
    }

    #[test]
    fn indexed_windows_match_flat_rows() {
        let chunks = [0, 3, 0, 1, 5, 0]
            .into_iter()
            .enumerate()
            .map(|(chunk, len)| {
                (0..len)
                    .map(|row| StyledLine::new(format!("{chunk}:{row}"), ThemeColor::Default))
                    .collect::<Arc<[_]>>()
            })
            .collect();
        let snapshot = HistorySnapshot::new(chunks, Vec::new());
        let flat: Vec<_> = snapshot
            .chunks()
            .iter()
            .flat_map(|chunk| chunk.iter())
            .collect();
        for start in 0..=flat.len() + 1 {
            for count in (0..=flat.len()).chain([usize::MAX]) {
                assert!(
                    snapshot.row_chunks(start, count).flatten().eq(flat
                        .iter()
                        .skip(start)
                        .take(count)
                        .copied())
                );
            }
        }
    }

    #[test]
    fn snapshots_share_history_and_clone_only_the_paint_tail() {
        let snapshot = HistorySnapshot::new(
            vec![vec![StyledLine::new("line", ThemeColor::Default); 10_000].into()],
            Vec::new(),
        );
        let cloned = snapshot.clone();
        assert!(Arc::ptr_eq(&snapshot.chunks, &cloned.chunks));
        assert_eq!(cloned.tail(24).len(), 24);
    }
}

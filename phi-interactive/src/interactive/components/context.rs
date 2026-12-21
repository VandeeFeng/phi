use phi_sdk::agent_instance::ContextEstimate;
use phi_tui::{StyledLine, StyledSegment, ThemeColor};

use super::format::context_usage_color;

const GRID_SIDE: usize = 10;
const GRID_CELLS: usize = GRID_SIDE * GRID_SIDE;
const GRID_GAP: &str = "    ";
const MIN_SPLIT_WIDTH: u16 = 69;

#[derive(Clone, Copy, PartialEq, Eq)]
enum GridRole {
    Overhead,
    Standard,
    Free,
}

struct Category {
    label: &'static str,
    tokens: u64,
    glyph: &'static str,
    color: ThemeColor,
    role: GridRole,
}

impl Category {
    fn filled(label: &'static str, tokens: u64, color: ThemeColor) -> Self {
        Self {
            label,
            tokens,
            glyph: "▣",
            color,
            role: GridRole::Standard,
        }
    }

    fn overhead(label: &'static str, tokens: u64, color: ThemeColor) -> Self {
        Self {
            role: GridRole::Overhead,
            ..Self::filled(label, tokens, color)
        }
    }

    fn free(tokens: u64) -> Self {
        Self {
            label: "Free space",
            tokens,
            glyph: "⛶",
            color: ThemeColor::Dim,
            role: GridRole::Free,
        }
    }

    fn min_cells(&self) -> usize {
        usize::from(self.role == GridRole::Overhead && self.tokens != 0)
    }

    fn buffer(tokens: u64) -> Self {
        Self {
            glyph: "⛝",
            ..Self::filled("Autocompact buffer", tokens, ThemeColor::Dim)
        }
    }
}

pub(super) fn render(estimate: &ContextEstimate, width: u16) -> Vec<StyledLine> {
    use ThemeColor::*;
    let window = estimate.context_window;
    let buffer = estimate.autocompact_buffer.unwrap_or_default();
    let mut categories = vec![
        Category::overhead("System prompt", estimate.system_prompt, Muted),
        Category::overhead("System tools", estimate.system_tools, Text),
        Category::overhead("MCP tools", estimate.mcp_tools, Border),
        Category::overhead("MCP server instructions", 0, Success),
        Category::overhead("Skills", estimate.prompt_appendix, Warning),
        Category::filled("Messages", estimate.messages, Active),
    ];
    let used = categories
        .iter()
        .fold(0u64, |sum, category| sum.saturating_add(category.tokens));
    if window != 0 {
        categories.extend([
            Category::free(window.saturating_sub(used).saturating_sub(buffer)),
            Category::buffer(buffer),
        ]);
    }
    let blank = || StyledLine::new("", Default);
    let mut legend = vec![
        StyledLine::new(&estimate.model_name, Title).bold(),
        StyledLine::new(&estimate.model_id, Muted),
        if window != 0 && estimate.auto_compact_window == Some(0) {
            StyledLine::new(
                format!("{}/0 tokens (no input budget)", tokens(used)),
                Warning,
            )
        } else {
            usage_summary(used, estimate.auto_compact_window.unwrap_or(window))
        },
        blank(),
        StyledLine::new(
            if estimate.auto_compact_window.is_some() && window != 0 {
                "Estimated tokens (% of model window)"
            } else {
                "Estimated tokens by category"
            },
            Muted,
        ),
    ];
    legend.extend(categories.iter().map(|category| {
        let count = if window == 0 {
            tokens(category.tokens)
        } else {
            format!(
                "{} ({})",
                tokens(category.tokens),
                format_percent(category.tokens as f64 * 100.0 / window as f64)
            )
        };
        StyledLine::segments([
            (format!("{}  ", category.glyph), category.color),
            (format!("{}: ", category.label), Text),
            (count, Muted),
        ])
    }));

    let mut lines = vec![StyledLine::new("Context usage", Title).bold()];
    // Keep the breakdown readable when the grid and legend cannot sit side by side.
    if window != 0 && width >= MIN_SPLIT_WIDTH {
        let cells = grid(&categories, window);
        for (row, line) in legend.into_iter().enumerate() {
            let mut segments = Vec::new();
            if let Some(cells) = cells.chunks(GRID_SIDE).nth(row) {
                for (index, cell) in cells.iter().enumerate() {
                    if index != 0 {
                        segments.push((" ".to_owned(), Default));
                    }
                    segments.push((cell.glyph.to_owned(), cell.color));
                }
            } else {
                segments.push((" ".repeat(GRID_SIDE * 2 - 1), Default));
            }
            segments.push((GRID_GAP.to_owned(), Default));
            if line.segments.is_empty() {
                segments.push((line.text, line.fg));
            } else {
                segments.extend(
                    line.segments
                        .iter()
                        .map(|segment| (segment.text().to_owned(), segment.color())),
                );
            }
            let combined = StyledLine::segments(segments);
            lines.push(if line.bold { combined.bold() } else { combined });
        }
    } else {
        lines.extend(legend);
    }
    lines.push(blank());
    let compact_window = match estimate.auto_compact_window {
        None => "off".to_owned(),
        Some(_) if window == 0 => "auto (window unknown)".to_owned(),
        Some(limit) => format!("auto ({} tokens)", tokens(limit)),
    };
    lines.push(StyledLine::rich_segments([
        StyledSegment::new("Auto-compact window:", Title).with_bold(true),
        StyledSegment::new(format!("  {compact_window}"), Text),
    ]));
    lines
}

fn grid(categories: &[Category], window: u64) -> Vec<&Category> {
    let mut cumulative = 0u128;
    let mut previous_end = 0;
    let window = u128::from(window);
    let mut counts: Vec<_> = categories
        .iter()
        .map(|category| {
            cumulative = (cumulative + u128::from(category.tokens)).min(window);
            let end = ((cumulative * GRID_CELLS as u128 + window / 2) / window) as usize;
            let count = (end - previous_end).max(category.min_cells());
            previous_end = end;
            count
        })
        .collect();

    // Pay for visibility from free space first, then trim from the end without hiding overhead.
    let mut excess = counts.iter().sum::<usize>().saturating_sub(GRID_CELLS);
    let indices = (0..categories.len()).rev();
    let free = indices
        .clone()
        .filter(|&index| categories[index].role == GridRole::Free);
    let other = indices.filter(|&index| categories[index].role != GridRole::Free);
    for index in free.chain(other) {
        let removed = excess.min(counts[index] - categories[index].min_cells());
        counts[index] -= removed;
        excess -= removed;
        if excess == 0 {
            break;
        }
    }

    categories
        .iter()
        .zip(counts)
        .flat_map(|(category, count)| std::iter::repeat_n(category, count))
        .collect()
}

fn tokens(count: u64) -> String {
    let scaled = if count >= 1_000_000 {
        Some((count as f64 / 1_000_000.0, 'M'))
    } else if count >= 1_000 {
        Some((count as f64 / 1_000.0, 'k'))
    } else {
        None
    };
    match scaled {
        Some((value, suffix)) => {
            format!("{}{suffix}", format!("{value:.1}").trim_end_matches(".0"))
        }
        None => count.to_string(),
    }
}

fn usage_summary(used: u64, window: u64) -> StyledLine {
    if window == 0 {
        return StyledLine::new(
            format!("{} tokens (window unknown)", tokens(used)),
            ThemeColor::Dim,
        );
    }
    let percent = used as f64 * 100.0 / window as f64;
    StyledLine::segments([
        (
            format!("{}/{} tokens ", tokens(used), tokens(window)),
            ThemeColor::Dim,
        ),
        (
            format!("({})", format_percent(percent)),
            context_usage_color(percent),
        ),
    ])
}

fn format_percent(value: f64) -> String {
    if value > 0.0 && value < 1.0 {
        format!("{}%", format!("{value:.1}").trim_end_matches(".0"))
    } else {
        format!("{value:.0}%")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn summary_dims_tokens_and_colors_percentage() {
        use ThemeColor::*;
        for (used, percent, color) in [
            (154_400, "(31%)", Dim),
            (400_000, "(80%)", Warning),
            (475_000, "(95%)", Error),
        ] {
            let line = usage_summary(used, 500_000);
            assert_eq!(line.segments[0].color(), Dim);
            assert!(line.segments[0].text().ends_with("/500k tokens "));
            assert_eq!(line.segments[1].text(), percent);
            assert_eq!(line.segments[1].color(), color);
        }
    }

    #[test]
    fn grid_shows_small_overhead_in_order() {
        use ThemeColor::*;
        let categories = [
            Category::overhead("System prompt", 3_300, Muted),
            Category::overhead("System tools", 3_400, Text),
            Category::overhead("MCP tools", 379, Border),
            Category::overhead("MCP server instructions", 0, Success),
            Category::overhead("Skills", 1_100, Warning),
            Category::filled("Messages", 146_200, Active),
            Category::free(345_621),
            Category::buffer(0),
        ];
        let labels: Vec<_> = grid(&categories, 500_000)
            .iter()
            .map(|cell| cell.label)
            .collect();
        assert_eq!(
            &labels[..4],
            &["System prompt", "System tools", "MCP tools", "Skills"]
        );
        assert!(labels[4..33].iter().all(|label| *label == "Messages"));
        assert!(labels[33..].iter().all(|label| *label == "Free space"));
        assert_eq!(labels.len(), GRID_CELLS);
    }

    proptest! {
        #[test]
        fn grid_covers_the_window(window in 101..=u64::MAX, used in any::<u64>(), buffer in any::<u64>()) {
            let categories = [
                Category::overhead("System prompt", 1, ThemeColor::Muted),
                Category::filled("Messages", used, ThemeColor::Active),
                Category::free(window.saturating_sub(1).saturating_sub(used).saturating_sub(buffer)),
                Category::buffer(buffer),
            ];
            let cells = grid(&categories, window);
            prop_assert_eq!(cells.len(), GRID_CELLS);
            prop_assert_eq!(cells[0].label, "System prompt");
            if used >= window {
                prop_assert!(cells[1..].iter().all(|cell| cell.label == "Messages"));
            }
        }
    }
}

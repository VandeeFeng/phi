use phi_sdk::transcript::ContextUsage;
use phi_tui::{
    RenderContext, StyledLine, StyledSegment, ThemeColor, Widget, home_to_tilde,
    text::{display_width, truncate},
};

use super::{conversation::UsageStats, format::context_usage_color};
use crate::session::Session;

pub(in crate::interactive) struct SessionFooter<'a> {
    pub(in crate::interactive) session: &'a Session,
    pub(in crate::interactive) git_branch: Option<&'a str>,
    pub(in crate::interactive) usage: &'a UsageStats,
    pub(in crate::interactive) compact_enabled: Option<bool>,
    pub(in crate::interactive) auto_compact_window: Option<u64>,
    pub(in crate::interactive) thinking_level: Option<&'a str>,
    pub(in crate::interactive) mcp_status: Option<&'a str>,
}

impl Widget for SessionFooter<'_> {
    type Action = ();

    fn render(&self, context: &RenderContext<'_>) -> Vec<StyledLine> {
        const MIN_GAP: usize = 2;
        let width = context.area.width;
        let columns = usize::from(width);
        let path = footer_left(self.session, self.git_branch);
        let window = self
            .auto_compact_window
            .unwrap_or(self.usage.context_window);
        let metrics = footer_metrics(self.session, self.usage, self.compact_enabled, window);
        let mut stats = truncate_with_ellipsis(metrics, width);
        let stats_width = display_width(&stats.text);
        let available = columns.saturating_sub(stats_width + MIN_GAP);
        if available > 0 {
            let mut model = self.session.model.to_string();
            if let Some(level) = self.thinking_level.filter(|level| !level.is_empty()) {
                model = format!("{model} • {level}");
            }
            if !self.session.provider.is_empty() {
                let full = format!("({}) {model}", self.session.provider);
                if display_width(&full) <= available {
                    model = full;
                }
            }
            let model = truncate(&model, available);
            if !model.is_empty() {
                let gap = columns - stats_width - display_width(&model);
                let mut segments = stats.segments;
                segments.push(StyledSegment::new(" ".repeat(gap), ThemeColor::Dim));
                segments.push(StyledSegment::new(model, ThemeColor::Dim));
                stats = StyledLine::rich_segments(segments);
            }
        }
        let mut lines = vec![
            truncate_with_ellipsis(StyledLine::segments([(path, ThemeColor::Dim)]), width)
                .fit(width),
            stats.fit(width),
        ];
        if let Some(status) = self.mcp_status.filter(|status| !status.trim().is_empty()) {
            lines.push(
                truncate_with_ellipsis(StyledLine::segments([(status, ThemeColor::Dim)]), width)
                    .fit(width),
            );
        }
        lines
    }
}

fn truncate_with_ellipsis(line: StyledLine, width: u16) -> StyledLine {
    const ELLIPSIS: &str = "...";
    let columns = usize::from(width);
    if display_width(&line.text) <= columns {
        return line;
    }
    let ellipsis = &ELLIPSIS[..columns.min(ELLIPSIS.len())];
    let kept = display_width(&truncate(&line.text, columns - ellipsis.len()));
    let mut segments = line.fit(kept as u16).segments;
    segments.push(StyledSegment::new(ellipsis, ThemeColor::Dim));
    StyledLine::rich_segments(segments)
}

fn footer_left(session: &Session, git_branch: Option<&str>) -> String {
    let mut pwd = home_to_tilde(session.working_dir.as_str());
    if let Some(branch) = git_branch.filter(|branch| !branch.is_empty()) {
        pwd = format!("{pwd} ({branch})");
    }
    if let Some(agent) = &session.startup_agent {
        pwd = format!("{pwd} @{}", agent.name());
    }
    if !session.name.is_empty() {
        pwd = format!("{pwd} • {}", session.name);
    }
    pwd
}

fn footer_metrics(
    session: &Session,
    usage: &UsageStats,
    compact_enabled: Option<bool>,
    window: u64,
) -> StyledLine {
    let mut context_color = ThemeColor::Dim;
    let auto = if compact_enabled == Some(true) {
        " (auto)"
    } else {
        ""
    };
    let context = if window == 0 {
        format!("?/?{auto}")
    } else if let ContextUsage::Known(tokens) = usage.context_usage {
        let percent = tokens as f64 * 100.0 / window as f64;
        context_color = context_usage_color(percent);
        format!("{percent:.1}%/{}{auto}", format_tokens(window))
    } else {
        format!("?/{}{auto}", format_tokens(window))
    };
    let tokens = if usage.input > 0 || usage.output > 0 {
        format!(
            "↑{} ↓{}",
            format_tokens(usage.input),
            format_tokens(usage.output)
        )
    } else {
        String::new()
    };
    let cache_read = if usage.cache_read > 0 {
        format!(" R{}", format_tokens(usage.cache_read))
    } else {
        String::new()
    };
    let subscription = matches!(session.provider.as_str(), "chatgpt" | "openai-codex");
    let cost = if usage.cost > 0.0 || subscription {
        format!(
            " ${:.3}{}",
            usage.cost,
            if subscription { " (sub)" } else { "" }
        )
    } else {
        String::new()
    };
    let metrics = format!("{tokens}{cache_read}{cost}")
        .trim_start()
        .to_string();
    let prefix = if metrics.is_empty() {
        metrics
    } else {
        format!("{metrics} ")
    };
    StyledLine::segments([(prefix, ThemeColor::Dim), (context, context_color)])
}

fn format_tokens(count: u64) -> String {
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else if count < 1_000_000 {
        format!("{}k", count.saturating_add(500) / 1_000)
    } else if count < 10_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else {
        format!("{}M", count.saturating_add(500_000) / 1_000_000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phi_tui::Theme;

    #[test]
    fn footer_uses_the_selected_session_directory() {
        let mut session =
            crate::session::new("test", "test", 128_000, &std::env::current_dir().unwrap());
        session.working_dir = "/tmp/phi-selected-workspace".into();
        session.name = "selected".into();
        assert_eq!(
            footer_left(&session, None),
            "/tmp/phi-selected-workspace • selected"
        );
        session.startup_agent = Some(std::sync::Arc::new(phi_sdk::agents::AgentDefinition::new(
            "reviewer",
            "Reviews changes",
            "Review only.",
        )));
        assert_eq!(
            footer_left(&session, Some("main")),
            "/tmp/phi-selected-workspace (main) @reviewer • selected"
        );
    }

    #[test]
    fn footer_context_colors_follow_usage_thresholds() {
        let session =
            crate::session::new("test", "test", 128_000, &std::env::current_dir().unwrap());
        let mut usage = UsageStats {
            input: 1_000,
            context_window: 128_000,
            ..UsageStats::default()
        };
        for (tokens, color) in [
            (0, ThemeColor::Dim),
            (70_000, ThemeColor::Dim),
            (70_001, ThemeColor::Warning),
            (90_000, ThemeColor::Warning),
            (90_001, ThemeColor::Error),
            (110_000, ThemeColor::Error),
        ] {
            usage.context_usage = ContextUsage::Known(tokens);
            let footer = SessionFooter {
                session: &session,
                git_branch: None,
                usage: &usage,
                compact_enabled: Some(true),
                auto_compact_window: Some(100_000),
                thinking_level: None,
                mcp_status: None,
            };
            for width in [18, 80] {
                let lines = footer.render(&RenderContext::width(width, &Theme::default()));
                let segments = &lines[1].segments;
                assert_eq!(segments[0].color(), ThemeColor::Dim);
                assert_eq!(segments[1].color(), color, "tokens={tokens}, width={width}");
                assert!(segments[1].text().contains('%'));
                if width == 18 {
                    assert!(lines[1].text.ends_with("..."));
                }
            }
        }
        let full = footer_metrics(&session, &usage, Some(false), usage.context_window);
        assert!(full.text.ends_with("85.9%/128k"));
        let metrics = footer_metrics(&session, &usage, None, 0);
        assert!(metrics.text.ends_with("?/?"));
        assert!(
            metrics
                .segments
                .iter()
                .all(|segment| segment.color() == ThemeColor::Dim)
        );
    }

    #[test]
    fn footer_auto_label_uses_only_committed_runtime_fact() {
        let session =
            crate::session::new("test", "test", 128_000, &std::env::current_dir().unwrap());
        let usage = UsageStats::default();
        assert!(
            footer_metrics(&session, &usage, Some(true), usage.context_window)
                .text
                .contains(" (auto)")
        );
        for fact in [Some(false), None] {
            assert!(
                !footer_metrics(&session, &usage, fact, usage.context_window)
                    .text
                    .contains(" (auto)")
            );
        }
    }

    #[test]
    fn footer_drops_provider_before_clipping_model() {
        let mut session = crate::session::new(
            "provider",
            "model",
            128_000,
            &std::env::current_dir().unwrap(),
        );
        session.working_dir = "/long/workspace".into();
        let footer = SessionFooter {
            session: &session,
            git_branch: None,
            usage: &UsageStats::default(),
            compact_enabled: None,
            auto_compact_window: None,
            thinking_level: Some("high"),
            mcp_status: Some("MCP connected"),
        };
        let theme = Theme::default();
        for (width, expected) in [
            (28, "?/?  (provider) model • high"),
            (27, "?/?            model • high"),
            (17, "?/?  model • high"),
            (9, "?/?  mode"),
            (5, "?/?"),
            (2, ".."),
            (28, "?/?  (provider) model • high"),
        ] {
            let lines = footer.render(&RenderContext::width(width, &theme));
            assert_eq!(lines[1].text.trim_end(), expected, "width={width}");
            if width == 9 {
                assert_eq!(lines[0].text, "/long/...");
                assert_eq!(lines[2].text, "MCP co...");
            }
        }
    }

    #[test]
    fn footer_preserves_layout_across_widths_and_mcp_status() {
        let mut session =
            crate::session::new("test", "test", 128_000, &std::env::current_dir().unwrap());
        session.name = "named session".into();
        let usage = UsageStats {
            input: 1_000,
            output: 500,
            cache_read: 200,
            cost: 0.125,
            context_window: 128_000,
            context_usage: ContextUsage::Known(0),
            ..UsageStats::default()
        };
        let theme = Theme::default();
        for width in [0, 1, 16, 80, 160] {
            for mcp_status in [None, Some(""), Some("  "), Some("MCP connected")] {
                let footer = SessionFooter {
                    session: &session,
                    git_branch: None,
                    usage: &usage,
                    compact_enabled: Some(true),
                    auto_compact_window: Some(96_000),
                    thinking_level: Some("high"),
                    mcp_status,
                };
                let lines = footer.render(&RenderContext::width(width, &theme));
                let has_mcp = mcp_status.is_some_and(|status| !status.trim().is_empty());
                assert_eq!(lines.len(), if has_mcp { 3 } else { 2 });
                assert!(
                    lines
                        .iter()
                        .all(|line| display_width(&line.text) <= width as usize)
                );
                if width == 160 {
                    assert!(
                        lines[1]
                            .text
                            .contains("↑1.0k ↓500 R200 $0.125 0.0%/96k (auto)")
                    );
                    assert!(lines[1].text.contains("(test) test • high"));
                    if has_mcp {
                        assert!(lines[2].text.starts_with("MCP connected"));
                    }
                }
            }
        }
    }
}

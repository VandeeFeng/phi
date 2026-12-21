use std::ops::Range;

use similar::{DiffTag, TextDiff};
use unicode_segmentation::UnicodeSegmentation;

use phi_tui::{BlockBody, DiffLine, DiffLineKind, DiffView, OutputSection, ThemeColor};

use phi_sdk::agent_instance::{BashCompletion, BashMode};
use phi_sdk::tools::{ToolDiffChange, ToolDiffChangeKind, ToolDiffDetails, ToolDisplay};
use phi_sdk::transcript::{ContentBlock, UserContentBlock};

use crate::interactive::state::SubagentStatus;

const CODEMODE_PREVIEW_CHARS: usize = 100;

pub(in crate::interactive) const IN_PROGRESS_MARKER: (&str, ThemeColor) =
    ("[-]", ThemeColor::Warning);
pub(in crate::interactive) const COMPLETED_MARKER: (&str, ThemeColor) =
    ("[x]", ThemeColor::Success);
pub(in crate::interactive) const FAILED_MARKER: (&str, ThemeColor) = ("[!]", ThemeColor::Error);
pub(in crate::interactive) const STOPPED_MARKER: (&str, ThemeColor) = ("[ ]", ThemeColor::Dim);

pub(super) fn context_usage_color(percent: f64) -> ThemeColor {
    const WARNING_PERCENT: f64 = 70.0;
    const ERROR_PERCENT: f64 = 90.0;

    if percent > ERROR_PERCENT {
        ThemeColor::Error
    } else if percent > WARNING_PERCENT {
        ThemeColor::Warning
    } else {
        ThemeColor::Dim
    }
}

pub(in crate::interactive) fn codemode_output_body(output: &str) -> BlockBody {
    let mut sections = Vec::new();
    let mut text = String::new();
    let mut preview_chars = None;
    for line in output.split_inclusive('\n') {
        let heading = line.starts_with("==> ") && line.trim_end().ends_with(" <==");
        let output_start = line.trim_end() == "Output:";
        let console_boundary = matches!(line.trim_end(), "<console_output>" | "</console_output>");
        let diagnostic = line.starts_with("[Full output: ")
            || line.starts_with("[Could not save full output: ")
            || line.starts_with("Script error:")
            || matches!(line.trim_end(), "<script_error>" | "</script_error>");
        if heading || output_start || console_boundary || diagnostic {
            if !text.is_empty() {
                sections.push(OutputSection {
                    text: std::mem::take(&mut text).into(),
                    preview_chars,
                });
            }
            if heading || output_start || console_boundary {
                sections.push(OutputSection {
                    text: line.to_string().into(),
                    preview_chars: None,
                });
                preview_chars = (line.starts_with("==> text ")
                    || output_start
                    || line.trim_end() == "<console_output>")
                    .then_some(CODEMODE_PREVIEW_CHARS);
                continue;
            }
            preview_chars = None;
        }
        text.push_str(line);
    }
    if !text.is_empty() {
        sections.push(OutputSection {
            text: text.into(),
            preview_chars,
        });
    }
    BlockBody::OutputSections(sections)
}

pub(in crate::interactive) fn tool_diff_view(details: &ToolDiffDetails) -> DiffView {
    let mut lines = Vec::new();
    for (index, hunk) in details.hunks.iter().enumerate() {
        if index > 0 {
            lines.push(DiffLine::omitted());
        }
        for group in hunk.changes.chunk_by(|left, right| {
            left.kind != ToolDiffChangeKind::Equal && right.kind != ToolDiffChangeKind::Equal
        }) {
            if let [old, new] = group
                && old.kind == ToolDiffChangeKind::Delete
                && new.kind == ToolDiffChangeKind::Insert
            {
                let (removed, added) = changed_words(&old.text, &new.text);
                lines.push(tool_diff_line(old, removed));
                lines.push(tool_diff_line(new, added));
            } else {
                lines.extend(
                    group
                        .iter()
                        .map(|change| tool_diff_line(change, Vec::new())),
                );
            }
        }
    }
    DiffView { lines }
}

fn changed_words(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    // Inline emphasis is optional; avoid expensive word diffs on minified lines.
    const MAX_INLINE_BYTES: usize = 4096;
    if old.len().max(new.len()) > MAX_INLINE_BYTES {
        return (Vec::new(), Vec::new());
    }

    let [mut old_offset, mut new_offset] = [old, new].map(indent_bytes);
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    let old_tokens = inline_tokens(&old[old_offset..]);
    let new_tokens = inline_tokens(&new[new_offset..]);
    let diff = TextDiff::from_slices(&old_tokens, &new_tokens);
    for op in diff.ops() {
        for (tokens, range, offset, highlights) in [
            (&old_tokens, op.old_range(), &mut old_offset, &mut removed),
            (&new_tokens, op.new_range(), &mut new_offset, &mut added),
        ] {
            let end = *offset + range.map(|i| tokens[i].len()).sum::<usize>();
            if op.tag() != DiffTag::Equal && *offset < end {
                highlights.push(*offset..end);
            }
            *offset = end;
        }
    }
    (removed, added)
}

fn indent_bytes(text: &str) -> usize {
    text.graphemes(true)
        .take_while(|part| part.chars().all(char::is_whitespace))
        .map(str::len)
        .sum()
}

fn inline_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut graphemes = text.grapheme_indices(true).peekable();
    while let Some((start, grapheme)) = graphemes.next() {
        let first = grapheme.chars().next().unwrap();
        // Magit's refinement separates lowercase words, capitals, and numbers.
        let continues: fn(char) -> bool = if first.is_lowercase()
            || (first.is_uppercase()
                && graphemes
                    .peek()
                    .is_some_and(|(_, next)| next.starts_with(char::is_lowercase)))
        {
            char::is_lowercase
        } else if first.is_uppercase() {
            char::is_uppercase
        } else if first.is_ascii_digit() {
            |ch| ch.is_ascii_digit()
        } else {
            tokens.push(grapheme);
            continue;
        };
        while graphemes
            .next_if(|(_, next)| next.starts_with(continues))
            .is_some()
        {}
        let end = graphemes.peek().map_or(text.len(), |&(offset, _)| offset);
        tokens.push(&text[start..end]);
    }
    tokens
}

fn tool_diff_line(change: &ToolDiffChange, highlights: Vec<Range<usize>>) -> DiffLine {
    let kind = match change.kind {
        ToolDiffChangeKind::Equal => DiffLineKind::Equal,
        ToolDiffChangeKind::Insert => DiffLineKind::Insert,
        ToolDiffChangeKind::Delete => DiffLineKind::Delete,
    };
    DiffLine::Change {
        kind,
        old_line: change.old_line,
        new_line: change.new_line,
        text: change.text.clone(),
        highlights,
    }
}

pub(in crate::interactive) fn format_default_tool_display(
    name: &str,
    args: &str,
) -> anyhow::Result<Option<ToolDisplay>> {
    Ok(match name {
        "Bash" | "bash" | "Read" | "read" | "Codemode" | "Write" | "Edit" => {
            Some(format_tool_display(name, args))
        }
        _ => {
            use phi_sdk::tools::ToolDisplayFormatter;
            return phi_sdk::extension::memory::MemoryToolDisplayFormatter
                .format_tool_display(name, args);
        }
    })
}

pub(in crate::interactive) fn format_agent_title(name: &str) -> String {
    format!("[agent] {name}")
}

pub(in crate::interactive) fn subagent_status_marker(
    status: SubagentStatus,
) -> (&'static str, ThemeColor) {
    match status {
        SubagentStatus::Running => IN_PROGRESS_MARKER,
        SubagentStatus::Success => COMPLETED_MARKER,
        SubagentStatus::Failed | SubagentStatus::Interrupted => FAILED_MARKER,
        SubagentStatus::Cancelled => STOPPED_MARKER,
    }
}

pub(super) fn format_tool_input(name: &str, input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let wrapped = format!("[{input}]");
    if matches!(name, "Codemode" | "Grep" | "Glob") {
        wrapped
    } else {
        phi_tui::abbreviate_home_paths(&wrapped)
    }
}

pub(in crate::interactive) fn format_tool_display(name: &str, args: &str) -> ToolDisplay {
    let title = match name {
        "bash" | "Bash" => "Bash",
        "read" | "Read" => "Read",
        _ => name,
    };
    let value = serde_json::from_str::<serde_json::Value>(args).ok();
    let input = value
        .as_ref()
        .and_then(|value| tool_invocation_input(name, value))
        .unwrap_or_else(|| args.to_string());
    let title_suffix = value
        .as_ref()
        .filter(|_| name.eq_ignore_ascii_case("bash"))
        .and_then(|value| {
            let mut suffix = String::new();
            if value.get("background").and_then(|value| value.as_bool()) == Some(true) {
                let completion = value
                    .get("completion")
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
                    .unwrap_or_default();
                suffix.push_str(" · ");
                suffix.push_str(bash_execution_label(BashMode::Background, completion));
            }
            if let Some(timeout) = value.get("timeout").and_then(|timeout| timeout.as_u64()) {
                suffix.push_str(&format!(" (timeout {timeout}s)"));
            }
            (!suffix.is_empty()).then_some(suffix)
        });
    ToolDisplay {
        title: Some(title.to_string()),
        input: Some(input),
        content: value.filter(|_| name == "Write").and_then(|value| {
            let content = value.get("content")?.as_str()?;
            (!content.is_empty()).then(|| content.to_owned())
        }),
        title_suffix,
        ..ToolDisplay::default()
    }
}

pub(in crate::interactive) fn bash_execution_label(
    mode: BashMode,
    completion: BashCompletion,
) -> &'static str {
    match (mode, completion) {
        (BashMode::Foreground, _) => "foreground",
        (BashMode::Background, BashCompletion::Passive) => "background-passive",
        (BashMode::Background, BashCompletion::Resume) => "background-resume",
    }
}

fn tool_invocation_input(name: &str, value: &serde_json::Value) -> Option<String> {
    let field = match name {
        "Codemode" => "code",
        "bash" | "Bash" => "command",
        "read" | "Read" => return Some(format_read_input(&tool_path(value)?, value)),
        _ => return tool_path(value),
    };
    value.get(field)?.as_str().map(str::to_string)
}

pub(super) fn tool_path_range(
    name: &str,
    args: &str,
    input: Option<&str>,
) -> Option<(std::ops::Range<usize>, String)> {
    let input = input?.strip_prefix('[')?.strip_suffix(']')?;
    let (range, path) = match name {
        "Grep" | "Glob" if input == args => json_path_range(input)?,
        "Read" | "read" | "Write" | "Edit" => {
            let args: serde_json::Value = serde_json::from_str(args).ok()?;
            let raw_path = args.get("path")?.as_str()?;
            let label = [phi_tui::compact_path(raw_path).as_str(), raw_path]
                .into_iter()
                .map(phi_tui::abbreviate_home_paths)
                .find(|path| {
                    input == path
                        || matches!(name, "Read" | "read")
                            && input == format_read_input(path, &args)
                })?;
            (1..1 + label.len(), raw_path.to_owned())
        }
        _ => return None,
    };
    (!path.trim().is_empty() && !path.chars().any(char::is_control)).then_some((range, path))
}

fn json_path_range(input: &str) -> Option<(std::ops::Range<usize>, String)> {
    #[derive(serde::Deserialize)]
    struct PathArgs<'input> {
        #[serde(borrow)]
        path: Option<&'input serde_json::value::RawValue>,
    }

    let raw = serde_json::from_str::<PathArgs<'_>>(input)
        .ok()?
        .path?
        .get();
    let label = raw.strip_prefix('"')?.strip_suffix('"')?;
    // The borrowed slice preserves the JSON spelling, including escapes.
    let start = label.as_ptr().addr() - input.as_ptr().addr() + 1;
    Some((start..start + label.len(), serde_json::from_str(raw).ok()?))
}

fn tool_path(value: &serde_json::Value) -> Option<String> {
    value.get("path")?.as_str().map(phi_tui::compact_path)
}

pub(in crate::interactive) fn text_from_user_blocks(blocks: &[UserContentBlock]) -> Option<String> {
    let text = blocks
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Text { text } => Some(text.as_str()),
            UserContentBlock::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

pub(in crate::interactive) fn text_from_blocks(blocks: &[ContentBlock]) -> Option<String> {
    let text = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

fn format_read_input(path: &str, value: &serde_json::Value) -> String {
    let Some(offset) = value.get("offset").and_then(|value| value.as_u64()) else {
        return path.to_string();
    };
    let Some(limit) = value.get("limit").and_then(|value| value.as_u64()) else {
        return format!("{path}:{}", offset.max(1));
    };
    let end = offset.saturating_add(limit).saturating_sub(1).max(offset);
    format!("{path}:{}-{end}", offset.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_words_only_in_isolated_replacements() {
        use ToolDiffChangeKind::{Delete, Equal, Insert};

        let change = |kind, text: &str| ToolDiffChange {
            kind,
            old_line: (kind != Insert).then_some(1),
            new_line: (kind != Delete).then_some(1),
            text: text.into(),
        };
        let diff = tool_diff_view(&ToolDiffDetails {
            hunks: vec![
                phi_sdk::tools::ToolDiffHunk {
                    changes: vec![
                        change(Delete, "\tlet color = '红';"),
                        change(Insert, "  let color = '绿';"),
                        change(Equal, "same"),
                        change(Delete, "first"),
                        change(Delete, "second"),
                        change(Insert, "third"),
                    ],
                },
                phi_sdk::tools::ToolDiffHunk {
                    changes: vec![change(Insert, "standalone")],
                },
            ],
            patch: None,
            first_changed_line: None,
        });
        let highlighted = diff
            .lines
            .iter()
            .map(|line| match line {
                DiffLine::Change {
                    text, highlights, ..
                } => highlights
                    .iter()
                    .map(|range| &text[range.clone()])
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            highlighted,
            [
                vec!["红"],
                vec!["绿"],
                vec![],
                vec![],
                vec![],
                vec![],
                vec![],
                vec![]
            ]
        );
        assert_eq!(
            changed_words(&"old".repeat(4096), "new"),
            (Vec::new(), Vec::new())
        );
    }

    #[test]
    fn inline_highlights_follow_code_boundaries() {
        for (old, new, removed, added) in [
            ("obj.foo", "obj.bar", vec!["foo"], vec!["bar"]),
            ("1.23", "1.24", vec!["23"], vec!["24"]),
            ("obj.foo", "obj::foo", vec!["."], vec!["::"]),
            ("\tfoo_bar", "  foo_baz", vec!["bar"], vec!["baz"]),
            ("getUser99", "getName100", vec!["User99"], vec!["Name100"]),
            ("getUser99", "getUser100", vec!["99"], vec!["100"]),
            (" \u{301}x", " \u{300}x", vec![" \u{301}"], vec![" \u{300}"]),
            (
                "a*\u{fe0f}\u{20e3}b",
                "a*b",
                vec!["*\u{fe0f}\u{20e3}"],
                vec!["*"],
            ),
        ] {
            let (old_ranges, new_ranges) = changed_words(old, new);
            for (text, ranges, expected) in [(old, old_ranges, removed), (new, new_ranges, added)] {
                let actual = ranges
                    .into_iter()
                    .map(|range| &text[range])
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected, "{old:?} -> {new:?}");
            }
        }
    }

    #[test]
    fn inline_highlights_mark_only_extra_spaces() {
        let narrow = "x = 1";
        let wide = "x  =  1";
        let (removed, added) = changed_words(narrow, wide);
        let (deleted, inserted) = changed_words(wide, narrow);
        assert!(removed.is_empty() && inserted.is_empty());
        // Either of two adjacent identical spaces can be the unmatched one.
        for ranges in [added, deleted] {
            let [left, right] = ranges.as_slice() else {
                panic!("expected a changed space on each side of '=': {ranges:?}");
            };
            assert!(matches!(left.start, 1 | 2) && matches!(right.start, 4 | 5));
            assert_eq!((&wide[left.clone()], &wide[right.clone()]), (" ", " "));
        }
    }

    #[test]
    fn bash_completion_labels_follow_execution_mode() {
        for name in ["Bash", "bash"] {
            for (options, expected) in [
                (serde_json::json!({}), None),
                (
                    serde_json::json!({"background": false, "completion": "passive"}),
                    None,
                ),
                (
                    serde_json::json!({"background": true}),
                    Some(" · background-resume"),
                ),
                (
                    serde_json::json!({"background": true, "completion": "resume"}),
                    Some(" · background-resume"),
                ),
                (
                    serde_json::json!({"background": true, "completion": "passive"}),
                    Some(" · background-passive"),
                ),
                (
                    serde_json::json!({"background": true, "completion": "passive", "timeout": 20}),
                    Some(" · background-passive (timeout 20s)"),
                ),
            ] {
                let mut args = options;
                args["command"] = serde_json::json!("cargo test");
                let display = format_tool_display(name, &args.to_string());
                assert_eq!(display.title_suffix.as_deref(), expected);
            }
        }
    }
}

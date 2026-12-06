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
        lines.extend(hunk.changes.iter().map(tool_diff_line));
    }
    DiffView { lines }
}

fn tool_diff_line(change: &ToolDiffChange) -> DiffLine {
    let kind = match change.kind {
        ToolDiffChangeKind::Equal => DiffLineKind::Equal,
        ToolDiffChangeKind::Insert => DiffLineKind::Insert,
        ToolDiffChangeKind::Delete => DiffLineKind::Delete,
    };
    DiffLine::change(kind, change.old_line, change.new_line, change.text.clone())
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

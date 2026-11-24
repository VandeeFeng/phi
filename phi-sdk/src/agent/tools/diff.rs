use std::fmt::Write as _;
use std::ops::Range;

use similar::{ChangeTag, DiffOp, TextDiff, udiff::UnifiedHunkHeader};

use crate::core::event::{ToolDiffChange, ToolDiffChangeKind, ToolDiffDetails, ToolDiffHunk};

const CONTEXT_LINES: usize = 4;
// Give the line diff room to align repeated lines beyond the displayed context.
const DIFF_MARGIN_LINES: usize = 32;

pub(super) fn file_diff(path: &str, old: &str, new: &str) -> ToolDiffDetails {
    diff_windows(
        path,
        old,
        new,
        std::iter::once((0..old.len(), 0..new.len())),
    )
}

pub(super) fn edit_diff(
    path: &str,
    old: &str,
    new: &str,
    replacements: &[(Range<usize>, Range<usize>)],
) -> ToolDiffDetails {
    // The line diff also recognizes lone CRs, unlike the LF window scanner.
    if has_lone_cr(old) || has_lone_cr(new) {
        return file_diff(path, old, new);
    }
    diff_windows(path, old, new, edit_windows(old, replacements))
}

fn has_lone_cr(text: &str) -> bool {
    text.match_indices('\r')
        .any(|(offset, _)| text.as_bytes().get(offset + 1) != Some(&b'\n'))
}

fn edit_windows(
    old: &str,
    replacements: &[(Range<usize>, Range<usize>)],
) -> Vec<(Range<usize>, Range<usize>)> {
    let mut windows: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for (before, after) in replacements {
        let start = old[..before.start]
            .rmatch_indices('\n')
            .nth(DIFF_MARGIN_LINES)
            .map_or(0, |(offset, _)| offset + 1);
        let end = old[before.end..]
            .match_indices('\n')
            .nth(DIFF_MARGIN_LINES)
            .map_or(old.len(), |(offset, _)| before.end + offset + 1);
        let new_end = after.end + (end - before.end);
        if let Some((old_window, new_window)) = windows.last_mut()
            && start <= old_window.end
        {
            old_window.end = end;
            new_window.end = new_end;
        } else {
            windows.push((start..end, after.start - (before.start - start)..new_end));
        }
    }
    windows
}

fn diff_windows(
    path: &str,
    old: &str,
    new: &str,
    windows: impl IntoIterator<Item = (Range<usize>, Range<usize>)>,
) -> ToolDiffDetails {
    let mut hunks = Vec::new();
    let mut patch = String::new();
    let mut first_changed_line = None;
    let (mut old_cursor, mut new_cursor) = (0, 0);
    let (mut old_lines, mut new_lines) = (0, 0);
    for (old_window, new_window) in windows {
        old_lines += old[old_cursor..old_window.start].matches('\n').count();
        new_lines += new[new_cursor..new_window.start].matches('\n').count();
        (old_cursor, new_cursor) = (old_window.start, new_window.start);
        let diff = TextDiff::from_lines(&old[old_window], &new[new_window]);
        for hunk in diff
            .unified_diff()
            .context_radius(CONTEXT_LINES)
            .iter_hunks()
        {
            if hunks.is_empty() {
                write!(patch, "--- {path}\n+++ {path}\n").unwrap();
            }
            let first = hunk.ops().first().unwrap();
            let last = hunk.ops().last().unwrap();
            let header = UnifiedHunkHeader::new(&[DiffOp::Replace {
                old_index: old_lines + first.old_range().start,
                old_len: last.old_range().end - first.old_range().start,
                new_index: new_lines + first.new_range().start,
                new_len: last.new_range().end - first.new_range().start,
            }]);
            writeln!(patch, "{header}").unwrap();
            let mut changes = Vec::new();
            for change in hunk.iter_changes() {
                let old_line = change.old_index().map(|index| old_lines + index + 1);
                let new_line = change.new_index().map(|index| new_lines + index + 1);
                if change.tag() != ChangeTag::Equal && first_changed_line.is_none() {
                    first_changed_line = new_line.or(old_line);
                }
                write!(patch, "{}{change}", change.tag()).unwrap();
                if change.missing_newline() {
                    writeln!(patch, "\\ No newline at end of file").unwrap();
                }
                changes.push(ToolDiffChange {
                    kind: map_kind(change.tag()),
                    old_line,
                    new_line,
                    text: change.value().trim_end_matches(['\r', '\n']).to_string(),
                });
            }
            hunks.push(ToolDiffHunk { changes });
        }
    }
    ToolDiffDetails {
        hunks,
        patch: Some(patch),
        first_changed_line,
    }
}

fn map_kind(tag: ChangeTag) -> ToolDiffChangeKind {
    match tag {
        ChangeTag::Equal => ToolDiffChangeKind::Equal,
        ChangeTag::Insert => ToolDiffChangeKind::Insert,
        ChangeTag::Delete => ToolDiffChangeKind::Delete,
    }
}

pub(super) fn format_preview(details: &ToolDiffDetails) -> String {
    let hunks = &details.hunks;
    let line_width = hunks
        .iter()
        .flat_map(|hunk| &hunk.changes)
        .flat_map(|change| [change.old_line, change.new_line])
        .flatten()
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    let omitted = format!(" {:>width$} ...", "", width = line_width);
    hunks
        .iter()
        .map(|hunk| {
            hunk.changes
                .iter()
                .map(|change| format_preview_change(change, line_width))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect::<Vec<_>>()
        .join(&format!("\n{omitted}\n"))
}

fn format_preview_change(change: &ToolDiffChange, line_width: usize) -> String {
    let (prefix, line) = match change.kind {
        ToolDiffChangeKind::Equal => (' ', change.old_line.or(change.new_line)),
        ToolDiffChangeKind::Insert => ('+', change.new_line),
        ToolDiffChangeKind::Delete => ('-', change.old_line),
    };
    format!(
        "{prefix}{:>width$} {}",
        line.unwrap_or_default(),
        change.text,
        width = line_width
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distant_edits_preserve_patch_and_global_line_numbers() {
        let old = (1..=10_000)
            .map(|line| format!("line {line}\r\n"))
            .collect::<String>();
        let first = old.find("line 10\r\n").unwrap();
        let nearby = old.find("line 20\r\n").unwrap();
        let last = old.find("line 10000\r\n").unwrap();
        let before_first = first..first + "line 10\r\n".len();
        let before_nearby = nearby..nearby + "line 20\r\n".len();
        let inserted = "first\r\nextra\r\n";
        let middle = "middle\r\n";
        let tail = "end";
        let new = format!(
            "{}{inserted}{}{middle}{}{tail}",
            &old[..first],
            &old[before_first.end..nearby],
            &old[before_nearby.end..last],
        );
        let new_nearby = first + inserted.len() + (nearby - before_first.end);
        let new_last = new.len() - tail.len();
        let replacements = [
            (before_first, first..first + inserted.len()),
            (before_nearby, new_nearby..new_nearby + middle.len()),
            (last..old.len(), new_last..new.len()),
        ];
        let local = edit_diff("test.txt", &old, &new, &replacements);
        let full = file_diff("test.txt", &old, &new);
        assert_eq!(local.hunks, full.hunks);
        assert_eq!(local.first_changed_line, Some(10));
        let expected_patch = TextDiff::from_lines(old.as_str(), new.as_str())
            .unified_diff()
            .header("test.txt", "test.txt")
            .context_radius(CONTEXT_LINES)
            .to_string();
        assert_eq!(local.patch.as_deref(), Some(expected_patch.as_str()));
        assert!(expected_patch.contains("+first\r\n"));
        assert!(expected_patch.ends_with("+end\n\\ No newline at end of file\n"));
    }

    #[test]
    fn generates_semantic_changes_patch_and_changed_line() {
        let diff = file_diff("test.txt", "a\nb\nc\n", "a\nB\nc\n");

        let changes = diff
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.changes)
            .collect::<Vec<_>>();
        assert!(changes.iter().any(|change| {
            change.kind == ToolDiffChangeKind::Delete
                && change.old_line == Some(2)
                && change.text == "b"
        }));
        assert!(changes.iter().any(|change| {
            change.kind == ToolDiffChangeKind::Insert
                && change.new_line == Some(2)
                && change.text == "B"
        }));
        assert!(diff.patch.as_deref().unwrap().contains("--- test.txt"));
        assert_eq!(diff.first_changed_line, Some(2));
        let preview = format_preview(&diff);
        assert!(preview.contains("-2 b"));
        assert!(preview.contains("+2 B"));

        let old = (1..=20).map(|line| format!("{line}\n")).collect::<Vec<_>>();
        let mut new = old.clone();
        new[1] = "two\n".to_string();
        new[18] = "nineteen\n".to_string();
        let distant = file_diff("test.txt", &old.concat(), &new.concat());
        assert_eq!(distant.hunks.len(), 2);
        assert!(format_preview(&distant).contains("..."));
    }
}

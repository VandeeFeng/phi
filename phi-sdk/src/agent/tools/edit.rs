use std::ops::Range;
use std::sync::Arc;

use rig::tool::{Tool, ToolExecutionError};

use crate::agent::tools::{
    EditArgs, TextReplacement, ToolError, check_perm_path_with_preview, diff, resolve_tool_path,
    with_file_mutation_queue,
};
use crate::core::event::{ToolDiffDetails, ToolResultDetails};
use crate::permission::runtime::PermissionRuntime;
use crate::sandbox::Sandbox;

pub struct EditTool {
    pub permission: Option<PermissionRuntime>,
    working_dir: std::path::PathBuf,
    sandbox: Arc<Sandbox>,
}

impl EditTool {
    pub fn new(
        permission: Option<PermissionRuntime>,
        working_dir: std::path::PathBuf,
        sandbox: Arc<Sandbox>,
    ) -> Self {
        Self {
            permission,
            working_dir,
            sandbox,
        }
    }
}

impl Tool for EditTool {
    const NAME: &'static str = "Edit";

    type Error = ToolError;
    type Args = EditArgs;
    type Output = String;

    fn description(&self) -> String {
        "Edit a single file using exact text replacement. In edits, each old_text must uniquely match a non-overlapping region of the original file.".to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Path to the file to edit (relative or absolute)" },
                "edits": {
                    "type": "array", "minItems": 1,
                    "description": "One or more replacements. Each target must match a unique, non-overlapping region of the original file, not the result of earlier edits.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_text": { "type": "string", "minLength": 1, "description": "Exact text to replace" },
                            "new_text": { "type": "string", "description": "Replacement text (empty to delete)" }
                        },
                        "required": ["old_text", "new_text"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["path", "edits"],
            "additionalProperties": false
        })
    }

    fn map_error(&self, error: ToolError) -> ToolExecutionError {
        error.into_file_feedback()
    }

    async fn call(
        &self,
        context: &mut rig::tool::ToolContext,
        args: EditArgs,
    ) -> Result<String, ToolError> {
        let path = resolve_tool_path(&self.working_dir, Some(&args.path));
        let path = path.to_string_lossy().into_owned();
        let edits = args.edits;
        if edits.is_empty() {
            return Err(ToolError::Msg("edits must not be empty.".into()));
        }
        if edits.iter().any(|edit| edit.old_text.is_empty()) {
            return Err(ToolError::Msg(
                "old_text must not be empty. Provide the exact text to replace.".into(),
            ));
        }

        check_perm_path_with_preview(&self.permission, "edit", &path, || async {
            let (diff, _, _) = prepare_edit(&path, &edits).await?;
            Ok(Some(diff::format_preview(&diff)))
        })
        .await?;

        with_file_mutation_queue(path.clone(), async {
            let (diff, after, count) = prepare_edit(&path, &edits).await?;
            self.sandbox
                .write_file(std::path::Path::new(&path), after.as_bytes(), false)
                .await
                .map_err(|error| ToolError::Msg(format!("Could not write '{path}': {error}")))?;
            context
                .insert_result(ToolResultDetails {
                    diff: Some(diff),
                    ..Default::default()
                })
                .map_err(|error| ToolError::Msg(error.to_string()))?;
            Ok(format!("Replaced {count} block(s) in {}.", args.path))
        })
        .await
    }
}

async fn prepare_edit(
    path: &str,
    edits: &[TextReplacement],
) -> Result<(ToolDiffDetails, String, usize), ToolError> {
    let original = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| ToolError::Msg(format!("Could not read '{path}': {error}")))?;
    let content = original.replace("\r\n", "\n");
    let removed_cr: Vec<_> = original
        .match_indices("\r\n")
        .enumerate()
        .map(|(removed, (offset, _))| offset - removed)
        .collect();
    let original_offset = |offset| offset + removed_cr.partition_point(|&cr| cr < offset);
    let mut replacements: Vec<(Range<usize>, &str)> = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        let target = edit.old_text.replace("\r\n", "\n");
        let label = format!("edits[{index}].old_text");
        let Some(first) = content.find(&target) else {
            return Err(ToolError::Msg(format!(
                "{label} not found in '{path}'. Check the exact text and whitespace."
            )));
        };
        let step = target.chars().next().unwrap().len_utf8();
        let positions = std::iter::successors(Some(first), |&previous| {
            let start = previous + step;
            content[start..]
                .find(&target)
                .map(|relative| start + relative)
        });
        let mut positions = positions.peekable();
        positions.next();
        if positions.peek().is_some() {
            let line_starts: Vec<_> = std::iter::once(0)
                .chain(content.match_indices('\n').map(|(pos, _)| pos + 1))
                .collect();
            const MAX_REPORTED_MATCHES: usize = 5;
            let mut matches = std::iter::once(first).chain(positions);
            let locations = matches
                .by_ref()
                .take(MAX_REPORTED_MATCHES)
                .map(|pos| {
                    line_starts
                        .partition_point(|&start| start <= pos)
                        .to_string()
                })
                .collect::<Vec<_>>()
                .join(", ");
            let more = if matches.next().is_some() {
                ", …"
            } else {
                ""
            };
            return Err(ToolError::Msg(format!(
                "{label} matched multiple times in '{path}' (lines {locations}{more}). Provide more surrounding context."
            )));
        }
        replacements.push((first..first + target.len(), &edit.new_text));
    }
    replacements.sort_unstable_by_key(|(range, _)| range.start);
    if replacements
        .windows(2)
        .any(|pair| pair[0].0.end > pair[1].0.start)
    {
        return Err(ToolError::Msg(format!(
            "Edit targets overlap in '{path}'. Merge them or target disjoint regions."
        )));
    }

    let mut after = String::with_capacity(original.len());
    let mut changed_ranges = Vec::new();
    let mut cursor = 0;
    for (range, replacement) in &replacements {
        let replacement = replacement.replace("\r\n", "\n");
        if replacement == content[range.clone()] {
            continue;
        }
        let start = original_offset(range.start);
        let end = original_offset(range.end);
        after.push_str(&original[cursor..start]);
        let new_start = after.len();
        if replacement.contains('\n') && line_uses_crlf(&original, start) {
            after.push_str(&replacement.replace('\n', "\r\n"));
        } else {
            after.push_str(&replacement);
        }
        changed_ranges.push((start..end, new_start..after.len()));
        cursor = end;
    }
    after.push_str(&original[cursor..]);
    if original == after {
        return Err(ToolError::Msg(format!("No changes made to '{path}'.")));
    }
    let diff = diff::edit_diff(path, &original, &after, &changed_ranges);
    Ok((diff, after, changed_ranges.len()))
}

fn line_uses_crlf(text: &str, start: usize) -> bool {
    text[start..]
        .find('\n')
        .map(|offset| start + offset)
        .or_else(|| text[..start].rfind('\n'))
        .is_some_and(|lf| text[..lf].ends_with('\r'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn batch_commits_against_original_and_reports_diff() {
        let (directory, tool) = edit_fixture();
        let path = directory.join("file.txt");
        let mut context = rig::tool::ToolContext::new();
        let result = tool
            .call(
                &mut context,
                batch(&[("beta", "gamma"), ("alpha", "beta\nextra")]),
            )
            .await;
        let changed = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
        assert_eq!(result.unwrap(), "Replaced 2 block(s) in file.txt.");
        assert_eq!(changed, "beta\r\nextra\r\ngamma\naaa");
        let details = context.result::<ToolResultDetails>().unwrap().unwrap();
        let diff = details.diff.as_ref().unwrap();
        assert_eq!(diff.first_changed_line, Some(1));
        assert!(diff.patch.as_deref().unwrap().contains("+extra\r\n"));
    }

    #[tokio::test]
    async fn invalid_batches_leave_file_and_result_unchanged() {
        let (directory, tool) = edit_fixture();
        let path = directory.join("file.txt");
        let mut observations = Vec::new();
        for (replacements, diagnostic) in [
            (&[][..], "edits must not be empty"),
            (&[("", "changed")][..], "old_text must not be empty"),
            (&[("alpha", "fresh"), ("fresh", "changed")][..], "not found"),
            (
                &[("alpha", "fresh"), ("alpha\nbeta", "changed")][..],
                "overlap",
            ),
            (
                &[("alpha", "fresh"), ("aa", "changed")][..],
                "matched multiple times",
            ),
            (&[("alpha\nbeta", "alpha\nbeta")][..], "No changes"),
        ] {
            let mut context = rig::tool::ToolContext::new();
            let result = tool.call(&mut context, batch(replacements)).await;
            observations.push((
                diagnostic,
                result,
                std::fs::read_to_string(&path).unwrap(),
                context.result::<ToolResultDetails>().unwrap().is_none(),
            ));
        }
        std::fs::remove_dir_all(directory).unwrap();
        for (diagnostic, result, content, no_details) in observations {
            assert!(
                matches!(&result, Err(ToolError::Msg(message)) if message.contains(diagnostic)),
                "{result:?}"
            );
            assert_eq!(content, ORIGINAL);
            assert!(no_details);
        }
    }

    const ORIGINAL: &str = "alpha\r\nbeta\naaa";

    fn edit_fixture() -> (std::path::PathBuf, EditTool) {
        let directory =
            std::path::Path::new("/tmp").join(format!("phi-edit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("file.txt"), ORIGINAL).unwrap();
        let tool = EditTool::new(
            None,
            directory.clone(),
            Arc::new(Sandbox::new(false, &directory).unwrap()),
        );
        (directory, tool)
    }

    fn batch(edits: &[(&str, &str)]) -> EditArgs {
        serde_json::from_value(serde_json::json!({
            "path": "file.txt",
            "edits": edits.iter().map(|(old_text, new_text)| serde_json::json!({ "old_text": old_text, "new_text": new_text })).collect::<Vec<_>>(),
        })).unwrap()
    }
}

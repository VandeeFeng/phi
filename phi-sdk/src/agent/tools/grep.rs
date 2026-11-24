use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use regex::RegexBuilder;
use rig::tool::Tool;
use tokio::process::Command;
use tokio::task::yield_now;

use crate::agent::tools::{
    GrepArgs, GrepOutputMode, MAX_GREP_RESULTS, ToolError, check_perm_path, is_skip_dir,
    normalize_search_glob, resolve_tool_path, search_glob,
};
use crate::permission::runtime::PermissionRuntime;

const MAX_PAGE_BYTES: usize = 50 * 1024;

pub struct GrepTool {
    pub permission: Option<PermissionRuntime>,
    working_dir: PathBuf,
}

impl GrepTool {
    pub fn new(permission: Option<PermissionRuntime>, working_dir: PathBuf) -> Self {
        Self {
            permission,
            working_dir,
        }
    }

    fn is_binary(data: &[u8]) -> bool {
        data.iter().take(8192).any(|&b| b == 0)
    }

    fn page_limit(args: &GrepArgs) -> usize {
        match args.head_limit.unwrap_or(MAX_GREP_RESULTS) {
            0 => usize::MAX,
            limit => limit,
        }
    }

    fn format_page(items: impl Iterator<Item = String>, args: &GrepArgs, source: &str) -> String {
        const CLIPPED_LINE: &str = "... [truncated]";
        let offset = args.offset.unwrap_or(0);
        let limit = Self::page_limit(args);
        let mut body = String::new();
        let mut count = 0;
        let mut truncated = false;
        for row in items.skip(offset) {
            if count == limit || (count != 0 && body.len() + 1 + row.len() > MAX_PAGE_BYTES) {
                truncated = true;
                break;
            }
            if count != 0 {
                body.push('\n');
            }
            if row.len() > MAX_PAGE_BYTES {
                let end = row.floor_char_boundary(MAX_PAGE_BYTES - CLIPPED_LINE.len());
                body.push_str(&row[..end]);
                body.push_str(CLIPPED_LINE);
            } else {
                body.push_str(&row);
            }
            count += 1;
        }
        if count == 0 {
            return "No matches found.".to_string();
        }
        let mut output = format!("{count} results ({source}):\n{body}");
        if truncated {
            output.push_str(&format!(
                "\n\n... output truncated; use offset={} to continue",
                offset.saturating_add(count)
            ));
        }
        output
    }

    async fn run_rg(
        args: &GrepArgs,
        search_path: &Path,
        search_root: &Path,
    ) -> Result<Option<String>, ToolError> {
        let output_mode = args.output_mode.unwrap_or(GrepOutputMode::FilesWithMatches);
        let mut cmd = Command::new("rg");
        cmd.current_dir(search_root);

        cmd.arg("--max-columns")
            .arg("500")
            .arg("--glob")
            .arg("!node_modules")
            .arg("--glob")
            .arg("!target");

        match output_mode {
            GrepOutputMode::Content => {
                cmd.arg("-n").arg("--with-filename");
                if let Some(context) = args.context_lines {
                    cmd.arg("-C").arg(context.to_string());
                }
            }
            GrepOutputMode::FilesWithMatches => {
                cmd.arg("-l");
            }
            GrepOutputMode::Count => {
                cmd.arg("-c").arg("--with-filename");
            }
        }

        if args.case_insensitive.unwrap_or(false) {
            cmd.arg("-i");
        }
        if args.multiline.unwrap_or(false) {
            cmd.arg("-U").arg("--multiline-dotall");
        }
        if let Some(file_type) = &args.file_type {
            cmd.arg("--type").arg(file_type);
        }
        if let Some(include) = &args.include {
            cmd.arg("--glob")
                .arg(normalize_search_glob(include).as_ref());
        }

        if args.pattern.starts_with('-') {
            cmd.arg("-e").arg(&args.pattern);
        } else {
            cmd.arg(&args.pattern);
        }

        cmd.arg(search_path);

        let output = match cmd.output().await {
            Ok(output) => output,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        if output.status.success() || output.status.code() == Some(1) {
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Ok(Some(Self::format_page(
                stdout.lines().map(str::to_owned),
                args,
                "ripgrep",
            )));
        }

        Err(ToolError::Msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }

    async fn run_builtin(
        args: &GrepArgs,
        search_path: &Path,
        search_root: &Path,
    ) -> Result<String, ToolError> {
        if args.multiline.unwrap_or(false) {
            return Err(ToolError::Msg(
                "multiline grep requires ripgrep to be installed".to_string(),
            ));
        }

        if args.file_type.is_some() {
            return Err(ToolError::Msg(
                "file_type grep requires ripgrep to be installed".to_string(),
            ));
        }

        let re = RegexBuilder::new(&args.pattern)
            .case_insensitive(args.case_insensitive.unwrap_or(false))
            .build()
            .map_err(|e| ToolError::Msg(format!("Invalid regex pattern: {}", e)))?;

        let context = args.context_lines.unwrap_or(0);
        let output_mode = args.output_mode.unwrap_or(GrepOutputMode::FilesWithMatches);

        let mut walker = WalkBuilder::new(search_path);
        if let Some(include) = &args.include {
            walker.overrides(search_glob(search_root, include)?);
        }
        let walker = walker
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .require_git(false)
            .hidden(false)
            .filter_entry(|entry| {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    !is_skip_dir(entry.file_name().to_str().unwrap_or(""))
                } else {
                    true
                }
            })
            .build();

        let mut file_count = 0;
        let mut visited = 0usize;
        let mut all_results: Vec<String> = Vec::new();
        let result_cap = args
            .offset
            .unwrap_or(0)
            .saturating_add(Self::page_limit(args))
            .saturating_add(1);

        for entry in walker
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        {
            visited += 1;
            if visited.is_multiple_of(32) {
                yield_now().await;
            }

            if all_results.len() >= result_cap {
                break;
            }

            if let Ok(meta) = entry.metadata()
                && meta.len() > 10 * 1024 * 1024
            {
                continue;
            }

            let path_str = entry.path().to_string_lossy().to_string();

            match tokio::fs::read(entry.path()).await {
                Ok(data) => {
                    if Self::is_binary(&data) {
                        continue;
                    }
                    file_count += 1;
                    let content = String::from_utf8_lossy(&data);
                    let lines: Vec<&str> = content.lines().collect();
                    let total = lines.len();

                    let match_lines: Vec<usize> = lines
                        .iter()
                        .enumerate()
                        .filter(|(_, l)| re.is_match(l))
                        .map(|(i, _)| i)
                        .collect();

                    if match_lines.is_empty() {
                        continue;
                    }

                    match output_mode {
                        GrepOutputMode::FilesWithMatches => {
                            all_results.push(path_str.clone());
                        }
                        GrepOutputMode::Count => {
                            all_results.push(format!("{}:{}", path_str, match_lines.len()));
                        }
                        GrepOutputMode::Content => {
                            if context == 0 {
                                for &ml in &match_lines {
                                    all_results.push(format!(
                                        "{}:{}:{}",
                                        path_str,
                                        ml + 1,
                                        lines[ml]
                                    ));
                                    if all_results.len() >= result_cap {
                                        break;
                                    }
                                }
                            } else {
                                let mut shown = vec![false; total];
                                for &ml in &match_lines {
                                    let start = ml.saturating_sub(context);
                                    let end = (ml + 1).saturating_add(context).min(total);
                                    for s in &mut shown[start..end] {
                                        *s = true;
                                    }
                                }

                                let mut i = 0;
                                while i < total && all_results.len() < result_cap {
                                    if !shown[i] {
                                        i += 1;
                                        continue;
                                    }

                                    if !all_results.is_empty() {
                                        all_results.push("--".to_string());
                                    }

                                    while i < total && shown[i] && all_results.len() < result_cap {
                                        let is_match = match_lines.binary_search(&i).is_ok();
                                        let sep = if is_match { ':' } else { '-' };
                                        all_results.push(format!(
                                            "{}-{}{} {}",
                                            path_str,
                                            i + 1,
                                            sep,
                                            lines[i]
                                        ));
                                        i += 1;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(_) => continue,
            }
        }

        Ok(Self::format_page(
            all_results.into_iter(),
            args,
            &format!("searched {file_count} files"),
        ))
    }
}

impl Tool for GrepTool {
    const NAME: &'static str = "Grep";

    type Error = ToolError;
    type Args = GrepArgs;
    type Output = String;

    fn description(&self) -> String {
        format!(
            "Search file contents for a regex pattern. Returns matching file paths by default. Set output_mode to content for matching lines with line numbers, or count for per-file counts. Each result page has a {} KiB body limit.",
            MAX_PAGE_BYTES / 1024
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regex pattern to search for (supports Rust regex syntax)"
                },
                "path": {
                    "type": "string",
                    "description": "File or directory to search (defaults to current working directory)"
                },
                "include": {
                    "type": "string",
                    "description": "Optional glob filter. Patterns with directory components are relative to the search directory (e.g. 'src/*.rs')."
                },
                "context_lines": {
                    "type": "integer",
                    "description": "In content mode, number of lines before and after each match (default: 0)"
                },
                "output_mode": {
                    "type": "string",
                    "enum": ["content", "files_with_matches", "count"],
                    "description": "Output mode. Defaults to files_with_matches."
                },
                "head_limit": {
                    "type": "integer",
                    "description": "Limit output entries. Defaults to 200. Use 0 for unlimited."
                },
                "offset": {
                    "type": "integer",
                    "description": "Skip this many output entries before applying head_limit."
                },
                "file_type": {
                    "type": "string",
                    "description": "File type filter, e.g. rust, js, py. Requires ripgrep."
                },
                "case_insensitive": {
                    "type": "boolean",
                    "description": "Search case-insensitively."
                },
                "multiline": {
                    "type": "boolean",
                    "description": "Allow matches across lines. Requires ripgrep."
                }
            },
            "required": ["pattern"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        args: GrepArgs,
    ) -> Result<String, ToolError> {
        let search_path = resolve_tool_path(&self.working_dir, args.path.as_deref());
        check_perm_path(
            &self.permission,
            "grep",
            search_path.to_string_lossy().as_ref(),
        )
        .await?;

        let search_root = if tokio::fs::metadata(&search_path).await?.is_dir() {
            search_path.as_path()
        } else {
            search_path.parent().unwrap_or(&search_path)
        };
        if let Some(output) = Self::run_rg(&args, &search_path, search_root).await? {
            return Ok(output);
        }

        Self::run_builtin(&args, &search_path, search_root).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_limited_pages_advance_by_rows_returned() {
        let rows = [
            "skipped".to_owned(),
            "x".repeat(MAX_PAGE_BYTES - "\nsecond".len()),
            "second".to_owned(),
            "界".repeat(MAX_PAGE_BYTES / '界'.len_utf8() + 1),
            "last".to_owned(),
        ];
        let mut args = serde_json::from_value::<GrepArgs>(serde_json::json!({
            "pattern": ".", "head_limit": 0,
        }))
        .unwrap();
        for (offset, next) in [(1, 3), (3, 4)] {
            args.offset = Some(offset);
            let output = GrepTool::format_page(rows.iter().cloned(), &args, "test");
            let (_, body) = output.split_once('\n').unwrap();
            let (body, notice) = body.split_once("\n\n").unwrap();
            assert_eq!(body.lines().count(), next - offset);
            assert!(body.len() <= MAX_PAGE_BYTES);
            assert!(notice.ends_with(&format!("offset={next} to continue")));
            if offset == 1 {
                assert_eq!(body.len(), MAX_PAGE_BYTES);
                assert!(body.ends_with("\nsecond"));
            } else {
                assert!(body.starts_with('界') && body.ends_with("[truncated]"));
            }
        }
        args.offset = Some(4);
        let output = GrepTool::format_page(rows.into_iter(), &args, "test");
        assert_eq!(output.split_once('\n').unwrap().1, "last");
    }

    #[tokio::test]
    async fn grep_paginates_only_matches_inside_include() {
        let root = Path::new("/tmp").join(format!("phi-grep-{}", uuid::Uuid::new_v4()));
        let search_path = root.join("app");
        for directory in ["src", "nested/src"] {
            std::fs::create_dir_all(search_path.join(directory)).unwrap();
            std::fs::write(
                search_path.join(directory).join("main.rs"),
                "needle first\nnot a match\nneedle last\n",
            )
            .unwrap();
        }
        let tool = GrepTool::new(None, root.clone());
        let mut observations = Vec::new();
        for offset in [0, 1] {
            let args = serde_json::from_value(serde_json::json!({
                "pattern": "needle", "path": "app", "include": "./src/*.rs",
                "output_mode": "content", "head_limit": 1, "offset": offset,
            }))
            .unwrap();
            let fallback = GrepTool::run_builtin(&args, &search_path, &search_path).await;
            let selected = tool.call(&mut rig::tool::ToolContext::new(), args).await;
            observations.push([fallback, selected]);
        }
        std::fs::remove_dir_all(root).unwrap();
        let path = search_path.join("src/main.rs");
        for (results, (line, truncated)) in observations
            .into_iter()
            .zip([("1:needle first", true), ("3:needle last", false)])
        {
            let expected = format!("{}:{line}", path.display());
            for output in results.map(Result::unwrap) {
                assert_eq!(output.lines().nth(1), Some(expected.as_str()));
                assert_eq!(output.contains("output truncated"), truncated);
            }
        }
    }
}

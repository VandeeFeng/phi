use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use ignore::{WalkBuilder, overrides::Override};
use rig::tool::Tool;
use tokio::process::Command;
use tokio::task::yield_now;

use crate::agent::tools::{
    GlobArgs, ToolError, check_perm_path, is_skip_dir, resolve_tool_path, search_glob,
};
use crate::permission::runtime::PermissionRuntime;

const MAX_GLOB_RESULTS: usize = 100;
const MAX_GLOB_BYTES: usize = 50 * 1024;

#[derive(Clone, Copy)]
struct WalkOptions {
    respect_ignores: bool,
    include_hidden: bool,
}

impl WalkOptions {
    fn from_env() -> Self {
        Self {
            respect_ignores: !GlobTool::is_env_truthy("PHI_GLOB_NO_IGNORE", false),
            include_hidden: GlobTool::is_env_truthy("PHI_GLOB_HIDDEN", true),
        }
    }
}

struct GlobPage<'a> {
    root: &'a Path,
    matcher: &'a Override,
    limit: usize,
    bytes: usize,
    paths: Vec<String>,
}

impl GlobPage<'_> {
    fn push(&mut self, relative_path: &Path) -> ControlFlow<()> {
        if self
            .matcher
            .matched(self.root.join(relative_path), false)
            .is_ignore()
        {
            return ControlFlow::Continue(());
        }
        let path = relative_path.to_string_lossy();
        let bytes = path.len() + usize::from(!self.paths.is_empty());
        if self.paths.len() >= self.limit || self.bytes + bytes > MAX_GLOB_BYTES {
            return ControlFlow::Break(());
        }
        self.bytes += bytes;
        self.paths.push(path.into_owned());
        ControlFlow::Continue(())
    }

    fn finish(self, end: ControlFlow<()>) -> String {
        if end.is_break() {
            let mut output = self.paths.join("\n");
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(
                "(Results are truncated. Consider using a more specific path or pattern.)",
            );
            output
        } else if self.paths.is_empty() {
            "No files found".to_string()
        } else {
            self.paths.join("\n")
        }
    }
}

pub struct GlobTool {
    pub permission: Option<PermissionRuntime>,
    working_dir: PathBuf,
}

impl GlobTool {
    pub fn new(permission: Option<PermissionRuntime>, working_dir: PathBuf) -> Self {
        Self {
            permission,
            working_dir,
        }
    }

    fn is_env_truthy(name: &str, default: bool) -> bool {
        std::env::var(name)
            .map(|value| matches!(value.as_str(), "1" | "true" | "TRUE" | "yes" | "on"))
            .unwrap_or(default)
    }

    fn split_absolute_pattern(pattern: &str) -> Option<(PathBuf, String)> {
        let path = Path::new(pattern);
        if !path.is_absolute() {
            return None;
        }

        let glob_index = pattern.find(['*', '?', '[', '{']).unwrap_or(pattern.len());
        let static_prefix = &pattern[..glob_index];
        let separator = static_prefix.rfind(['/', std::path::MAIN_SEPARATOR])?;
        let base = if separator == 0 {
            PathBuf::from("/")
        } else {
            PathBuf::from(&pattern[..separator])
        };
        let relative = pattern[separator + 1..].to_string();
        Some((base, relative))
    }

    async fn run_rg(
        mut page: GlobPage<'_>,
        options: WalkOptions,
    ) -> Result<Option<String>, ToolError> {
        let mut cmd = Command::new("rg");
        cmd.current_dir(page.root);
        cmd.arg("--no-config").arg("--files").arg("--sort=modified");

        // Positive rg globs override ignore rules; apply the same matcher after either traversal.
        if options.respect_ignores {
            cmd.arg("--no-require-git");
        } else {
            cmd.arg("--no-ignore");
        }
        if options.include_hidden {
            cmd.arg("--hidden");
        }

        cmd.arg("--glob")
            .arg("!node_modules")
            .arg("--glob")
            .arg("!target")
            .arg(".");

        let output = match cmd.output().await {
            Ok(output) => output,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        if output.status.success() || output.status.code() == Some(1) {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let end = stdout.lines().try_for_each(|path| {
                let path = Path::new(path);
                page.push(path.strip_prefix(".").unwrap_or(path))
            });
            return Ok(Some(page.finish(end)));
        }

        Err(ToolError::Msg(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }

    async fn run_builtin(mut page: GlobPage<'_>, options: WalkOptions) -> String {
        let walker = WalkBuilder::new(page.root)
            .standard_filters(options.respect_ignores)
            .require_git(false)
            .hidden(!options.include_hidden)
            .filter_entry(|entry| {
                entry.depth() == 0
                    || !entry.file_type().is_some_and(|kind| kind.is_dir())
                    || !is_skip_dir(entry.file_name().to_str().unwrap_or(""))
            })
            .build();
        for (index, entry) in walker.enumerate() {
            if index.is_multiple_of(64) {
                yield_now().await;
            }
            let Ok(entry) = entry else {
                continue;
            };
            if entry.file_type().is_some_and(|kind| kind.is_file())
                && let Ok(relative) = entry.path().strip_prefix(page.root)
                && let ControlFlow::Break(()) = page.push(relative)
            {
                return page.finish(ControlFlow::Break(()));
            }
        }
        page.finish(ControlFlow::Continue(()))
    }
}

impl Tool for GlobTool {
    const NAME: &'static str = "Glob";

    type Error = ToolError;
    type Args = GlobArgs;
    type Output = String;

    fn description(&self) -> String {
        format!(
            "Find files by glob pattern. Returns paths relative to the search directory. Respects .gitignore by default. Output is capped at {MAX_GLOB_RESULTS} paths or {} KiB, whichever comes first.",
            MAX_GLOB_BYTES / 1024
        )
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob pattern. Patterns with directory components are relative to the search directory, e.g. '*', '*.rs', '**/*.json', or 'src/**/*.test.ts'" },
                "path": { "type": "string", "description": "Directory to search in (default: current directory; empty means current directory)" },
                "limit": { "type": "integer", "description": format!("Maximum number of results (default and hard cap: {MAX_GLOB_RESULTS})") }
            },
            "required": ["pattern"]
        })
    }

    async fn call(
        &self,
        _context: &mut rig::tool::ToolContext,
        mut args: GlobArgs,
    ) -> Result<String, ToolError> {
        if args.pattern.trim().is_empty() {
            return Err(ToolError::Msg(
                "Glob pattern is required. Use '*' to list files in the current directory or '**/*' to search recursively."
                    .to_string(),
            ));
        }

        let mut search_path = resolve_tool_path(&self.working_dir, args.path.as_deref());
        if let Some((base, pattern)) = Self::split_absolute_pattern(&args.pattern) {
            search_path = resolve_tool_path(&self.working_dir, base.to_str());
            args.pattern = format!("/{pattern}");
        }
        check_perm_path(
            &self.permission,
            "glob",
            search_path.to_string_lossy().as_ref(),
        )
        .await?;

        if !tokio::fs::metadata(&search_path).await?.is_dir() {
            return Err(ToolError::Msg(format!(
                "Not a directory: {}",
                search_path.display()
            )));
        }
        let limit = args.limit.unwrap_or(MAX_GLOB_RESULTS).min(MAX_GLOB_RESULTS);

        let options = WalkOptions::from_env();
        let matcher = search_glob(&search_path, &args.pattern)?;
        let page = || GlobPage {
            root: &search_path,
            matcher: &matcher,
            limit,
            bytes: 0,
            paths: Vec::new(),
        };
        if let Some(output) = Self::run_rg(page(), options).await? {
            return Ok(output);
        }
        Ok(Self::run_builtin(page(), options).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn glob_pages_only_eligible_paths() {
        let root = Path::new("/tmp").join(format!("phi-glob-{}", uuid::Uuid::new_v4()));
        for (name, content) in [
            (".gitignore", "src/ignored.rs\n"),
            ("src/ignored.rs", ""),
            ("src/.hidden.rs", ""),
            ("src/main.rs", ""),
            ("nested/src/other.rs", ""),
        ] {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let matcher = search_glob(&root, "./src/*.rs").unwrap();
        let mut observations = Vec::new();
        for (options, limit, expected, truncated) in [
            (
                WalkOptions {
                    respect_ignores: true,
                    include_hidden: false,
                },
                1,
                &["src/main.rs"][..],
                false,
            ),
            (
                WalkOptions {
                    respect_ignores: false,
                    include_hidden: true,
                },
                3,
                &["src/.hidden.rs", "src/ignored.rs", "src/main.rs"],
                false,
            ),
            (
                WalkOptions {
                    respect_ignores: true,
                    include_hidden: false,
                },
                0,
                &[],
                true,
            ),
        ] {
            let page = || GlobPage {
                root: &root,
                matcher: &matcher,
                limit,
                bytes: 0,
                paths: Vec::new(),
            };
            let builtin = GlobTool::run_builtin(page(), options).await;
            let rg = GlobTool::run_rg(page(), options).await;
            observations.push((expected, truncated, builtin, rg));
        }
        std::fs::remove_dir_all(&root).unwrap();
        for (expected, truncated, builtin, rg) in observations {
            for output in std::iter::once(builtin).chain(rg.unwrap()) {
                let mut paths = output.lines().take(expected.len()).collect::<Vec<_>>();
                paths.sort_unstable();
                assert_eq!(paths, expected);
                assert_eq!(
                    output.lines().count(),
                    expected.len() + usize::from(truncated)
                );
                assert_eq!(output.contains("Results are truncated"), truncated);
            }
        }
    }
}

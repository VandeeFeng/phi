use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde_json::{Value, json};

use crate::commands::{MemoryCheckOptions, MemoryScope};
use phi_sdk::extension::memory::{
    MemoryConfig, MemoryService, MemorySettings, TapeAnchor, TapeQuery, TapeService,
    get_global_memory_dir, get_memory_repo_dir, is_memory_initialized, list_memory_files,
    require_tape_workspace, settings_from_config, tape_gate_enabled,
};

#[derive(Debug, Clone)]
pub(crate) enum MemoryNotice {
    Warning { message: String },
    Info { message: String },
}

#[derive(Clone)]
pub(crate) struct MemoryAdministration {
    configured: bool,
    memory: MemoryConfig,
    working_dir: PathBuf,
}

impl MemoryAdministration {
    pub(crate) fn new(memory: Option<&MemoryConfig>, startup_dir: &std::path::Path) -> Self {
        Self {
            configured: memory.is_some(),
            memory: memory.cloned().unwrap_or_default(),
            working_dir: startup_dir.to_path_buf(),
        }
    }

    fn memory_path_settings(&self) -> Value {
        let path = self
            .memory
            .memory_dir
            .as_ref()
            .and_then(|dir| dir.local_path.as_ref());
        json!({"memory": {"memoryDir": {"localPath": path}}})
    }

    pub(crate) fn check(&self, options: &MemoryCheckOptions) -> Vec<MemoryNotice> {
        if !self.memory.enabled {
            return vec![MemoryNotice::Warning {
                message: format!(
                    "Settings.json: {}\nMemory is disabled.",
                    json!({"memory": {"enabled": false}})
                ),
            }];
        }
        let settings = settings_from_config(&self.memory);
        let workspace = match phi_sdk::workspace::WorkspaceMeta::discover(&self.working_dir, None) {
            Ok(workspace) => workspace,
            Err(error) => {
                return vec![MemoryNotice::Warning {
                    message: format!("Memory workspace unavailable: {error:#}"),
                }];
            }
        };
        let path_settings = self.memory_path_settings();
        let repo_dir = get_memory_repo_dir(&settings);
        let memory_dir = repo_dir.join(workspace.name());
        let status = std::fs::metadata(&repo_dir);
        let (repo_status, repo_warning) = match status {
            Ok(metadata) if !metadata.is_dir() => {
                return vec![MemoryNotice::Warning {
                    message: format!(
                        "Settings.json: {path_settings}\nMemory path {} is not a directory.",
                        repo_dir.display()
                    ),
                }];
            }
            Ok(_) => match MemoryService::repository_is_dirty(&settings) {
                Ok(true) => ("Uncommitted changes".to_owned(), true),
                Ok(false) => ("Clean".to_owned(), false),
                Err(error) => (
                    format!("Unavailable at {}: {error:#}", repo_dir.display()),
                    true,
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ("Not cloned".to_owned(), false)
            }
            Err(error) => {
                return vec![MemoryNotice::Warning {
                    message: format!(
                        "Settings.json: {path_settings}\nCannot access Memory directory {}: {error}",
                        repo_dir.display()
                    ),
                }];
            }
        };
        if !is_memory_initialized(&memory_dir) {
            return vec![MemoryNotice::Info {
                message: format!(
                    "Settings.json: {path_settings}\nMemory: {} | Status: Not initialized | Repo: {repo_status} | Use /memory-init to set up | Path: {}",
                    workspace.name(),
                    memory_dir.display()
                ),
            }];
        }
        let (project_file_count, list_failed) = match list_memory_files(&memory_dir) {
            Ok(files) => (files.len().to_string(), false),
            Err(error) => (format!("Unavailable: {error:#}"), true),
        };
        let message = format!(
            "Memory: {} | Repo: {repo_status} | Files: {project_file_count} | Path: {}",
            workspace.name(),
            memory_dir.display()
        );
        let mut notices = vec![if list_failed || repo_warning {
            MemoryNotice::Warning {
                message: format!("Settings.json: {path_settings}\n{message}"),
            }
        } else {
            MemoryNotice::Info { message }
        }];
        let global = options.scope == MemoryScope::Global;
        let memory_scope = if global {
            get_global_memory_dir(&settings)
        } else {
            Some(memory_dir)
        };
        let Some(memory_scope) = memory_scope.filter(|path| path.exists()) else {
            notices.push(MemoryNotice::Warning {
                message: format!(
                    "Memory {} directory is not configured or does not exist.",
                    if global { "global" } else { "project" }
                ),
            });
            return notices;
        };
        notices.push(
            match render_memory_tree(&memory_scope, options.max_tree_lines) {
                Ok(message) => MemoryNotice::Info { message },
                Err(error) => MemoryNotice::Warning {
                    message: format!("{error:#}"),
                },
            },
        );
        notices
    }

    pub(crate) fn rewind_annotations(&self, session_id: &str) -> RewindAnnotations {
        if !self.configured {
            return RewindAnnotations::default();
        }
        let settings = settings_from_config(&self.memory);
        let label_prefix = settings
            .tape
            .as_ref()
            .and_then(|tape| tape.anchor.as_ref())
            .and_then(|anchor| anchor.label_prefix.clone())
            .unwrap_or_default();
        let anchors = (|| {
            if !tape_gate_enabled(&settings, &self.working_dir) {
                return None;
            }
            let workspace =
                phi_sdk::workspace::WorkspaceMeta::discover(&self.working_dir, None).ok()?;
            self.read_tape(
                &settings,
                workspace.name(),
                TapeQuery {
                    session_id: Some(session_id.into()),
                    ..Default::default()
                },
            )
            .ok()
            .map(|(_, anchors)| anchors)
        })()
        .unwrap_or_default();
        RewindAnnotations {
            anchors,
            label_prefix,
        }
    }

    pub(crate) fn refresh(&self) -> MemoryNotice {
        let settings = json!({"memory": {"enabled": self.memory.enabled}});
        let reason = if self.memory.enabled {
            "Manual memory context refresh is not implemented."
        } else {
            "Memory is disabled."
        };
        MemoryNotice::Warning {
            message: format!("Settings.json: {settings}\n{reason}"),
        }
    }

    pub(crate) fn review(&self, limit: usize) -> anyhow::Result<TapeReview> {
        let workspace = require_tape_workspace(&self.memory, &self.working_dir)?;
        let settings = settings_from_config(&self.memory);
        let (tape, anchors) = self
            .read_tape(
                &settings,
                workspace.name(),
                TapeQuery {
                    limit: Some(limit),
                    ..Default::default()
                },
            )
            .with_context(|| {
                format!(
                    "Settings.json: {}\nTape review failed",
                    self.memory_path_settings()
                )
            })?;
        Ok(TapeReview::new(anchors, tape))
    }

    fn read_tape(
        &self,
        settings: &MemorySettings,
        project_name: &str,
        query: TapeQuery,
    ) -> anyhow::Result<(TapeService, Vec<TapeAnchor>)> {
        let memory_dir = get_memory_repo_dir(settings).join(project_name);
        let tape = TapeService::create(
            &memory_dir,
            project_name,
            query.session_id.as_deref().unwrap_or_default(),
            self.working_dir.display().to_string(),
        )
        .with_context(|| format!("Cannot open Tape storage at {}", memory_dir.display()))?;
        let anchors = tape
            .search(query)
            .with_context(|| format!("Cannot read Tape anchors at {}", memory_dir.display()))?;
        Ok((tape, anchors))
    }
}

fn render_memory_tree(memory_dir: &Path, max_lines: usize) -> anyhow::Result<String> {
    let tree = std::process::Command::new("tree")
        .args(["-L", "3", "-I", "node_modules", "--noreport"])
        .arg(memory_dir)
        .output();
    let output = match tree {
        Ok(output) if output.status.success() => output,
        _ => {
            let output = std::process::Command::new("find")
                .arg(memory_dir)
                .args(["-type", "d", "-not", "-path", "*/node_modules/*"])
                .output()
                .with_context(|| format!("Cannot run find for {}", memory_dir.display()))?;
            anyhow::ensure!(
                output.status.success(),
                "Cannot list directories at {} (find {}): {}",
                memory_dir.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            output
        }
    };
    let max_lines = max_lines.max(1);
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.trim().lines();
    let mut result = lines
        .by_ref()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n");
    if lines.next().is_some() {
        result.push_str("\n...");
    }
    Ok(result)
}

#[derive(Default)]
pub(crate) struct RewindAnnotations {
    pub anchors: Vec<TapeAnchor>,
    pub label_prefix: String,
}

#[derive(Clone)]
pub(crate) struct TapeReview(Arc<Mutex<OpenedTapeReview>>);

struct OpenedTapeReview {
    tape: TapeService,
    anchors: Vec<TapeAnchor>,
}

impl TapeReview {
    pub(crate) fn new(mut anchors: Vec<TapeAnchor>, tape: TapeService) -> Self {
        anchors.sort_by(|left, right| right.timestamp.cmp(&left.timestamp));
        Self(Arc::new(Mutex::new(OpenedTapeReview { tape, anchors })))
    }

    pub(crate) fn snapshot(&self) -> Vec<TapeAnchor> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .anchors
            .clone()
    }

    pub(crate) fn delete(&self, anchor_id: &str) -> anyhow::Result<Vec<TapeAnchor>> {
        let mut review = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        anyhow::ensure!(
            review.tape.delete_anchor(anchor_id)?,
            "memory anchor not found"
        );
        review.anchors.retain(|anchor| anchor.id != anchor_id);
        Ok(review.anchors.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phi_sdk::extension::memory::{TapeAnchorType, get_memory_dir};

    fn administration(root: &std::path::Path) -> MemoryAdministration {
        MemoryAdministration {
            configured: true,
            memory: serde_json::from_value(serde_json::json!({
                "memoryDir": {"localPath": root.join("memory"), "globalMemory": "global"},
                "tape": {"enabled": true, "onlyGit": false, "anchor": {"labelPrefix": "startup/"}}
            }))
            .unwrap(),
            working_dir: root.join("project"),
        }
    }

    #[test]
    fn memory_check_preserves_initialization_global_and_dirty_notices() {
        let root = std::env::temp_dir().join(format!("phi-memory-admin-{}", uuid::Uuid::new_v4()));
        let admin = administration(&root);
        let options = MemoryCheckOptions {
            scope: MemoryScope::Global,
            max_tree_lines: 1,
        };
        std::fs::create_dir_all(&admin.working_dir).unwrap();
        let notices = admin.check(&options);
        assert!(matches!(&notices[..], [MemoryNotice::Info { message }]
            if message.contains("Not initialized") && message.contains("Not cloned")));
        let settings = settings_from_config(&admin.memory);
        let memory_dir = get_memory_dir(&settings, &admin.working_dir).unwrap();
        std::fs::create_dir_all(memory_dir.join("core")).unwrap();
        let notices = admin.check(&options);
        assert!(matches!(&notices[1], MemoryNotice::Warning { message }
            if message == "Memory global directory is not configured or does not exist."));
        let global = get_global_memory_dir(&settings).unwrap();
        std::fs::create_dir_all(global.join("core")).unwrap();
        let repo = get_memory_repo_dir(&settings);
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&repo)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.join("dirty.md"), "fixture").unwrap();
        let notices = admin.check(&options);
        assert!(matches!(&notices[0], MemoryNotice::Warning { message }
            if message.contains("Uncommitted changes") && message.contains(&memory_dir.display().to_string())));
        assert!(matches!(&notices[1], MemoryNotice::Info { message }
            if message.contains(&global.display().to_string()) && message.ends_with("\n...")
            && message.lines().count() == options.max_tree_lines + 1));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn check_explains_unusable_memory_paths() {
        let root = tempfile::TempDir::with_prefix_in("phi-memory-check-", "/tmp").unwrap();
        let admin = administration(root.path());
        std::fs::create_dir(&admin.working_dir).unwrap();
        let path = root.path().join("memory");
        std::fs::write(&path, "not a directory").unwrap();
        let notices = admin.check(&MemoryCheckOptions {
            scope: MemoryScope::Project,
            max_tree_lines: 1,
        });
        assert!(notices.iter().any(|notice| matches!(notice, MemoryNotice::Warning { message }
            if message.contains(&path.display().to_string()) && message.contains("not a directory"))), "{notices:?}");
    }

    #[test]
    fn review_reports_gate_and_storage_errors() {
        let root = tempfile::TempDir::with_prefix_in("phi-memory-review-", "/tmp").unwrap();
        let mut admin = administration(root.path());
        std::fs::create_dir(&admin.working_dir).unwrap();
        let repo = root.path().join("memory");
        let project = repo.join("project");

        let tape = admin.memory.tape.as_mut().unwrap();
        tape.exclude_dirs = vec![root.path().display().to_string()];
        let message = admin.review(10).err().unwrap().to_string();
        assert!(
            message.contains("excludeDirs") && message.contains("is inside"),
            "{message}"
        );
        assert!(
            message.contains(&admin.working_dir.display().to_string()),
            "{message}"
        );
        assert!(!repo.exists());

        admin.memory.tape.as_mut().unwrap().exclude_dirs.clear();
        std::fs::write(&repo, "not a directory").unwrap();
        let error = admin.review(10).err().unwrap();
        assert!(error.to_string().contains("localPath"), "{error:#}");
        assert!(format!("{error:#}").contains(&format!(
            "Cannot open Tape storage at {}",
            project.display()
        )));

        std::fs::remove_file(&repo).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let index = project.join("project__anchors.jsonl");
        std::fs::create_dir(&index).unwrap();
        let message = format!("{:#}", admin.review(10).err().unwrap());
        assert!(message.contains("Cannot read Tape anchors"), "{message}");
        assert!(message.contains(&index.display().to_string()), "{message}");
    }

    #[test]
    fn opened_review_keeps_loaded_subset_and_scope_across_settings_changes() {
        const CHILD_FLAG: &str = "PHI_TEST_MEMORY_REVIEW";
        if std::env::var_os(CHILD_FLAG).is_none() {
            let root = std::env::temp_dir()
                .join(format!("phi-memory-review-child-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "interactive::memory::tests::opened_review_keeps_loaded_subset_and_scope_across_settings_changes", "--nocapture"])
                .env(CHILD_FLAG, "1").env("PHI_SESSION_DIR", root.join("sessions"))
                .status().unwrap();
            std::fs::remove_dir_all(root).unwrap();
            assert!(status.success());
            return;
        }
        let root = std::env::temp_dir().join(format!("phi-memory-admin-{}", uuid::Uuid::new_v4()));
        let mut admin = administration(&root);
        std::fs::create_dir_all(&admin.working_dir).unwrap();
        let settings = settings_from_config(&admin.memory);
        let tape = TapeService::create(
            get_memory_dir(&settings, &admin.working_dir).unwrap(),
            "project",
            "",
            admin.working_dir.display().to_string(),
        )
        .unwrap();
        let mut session =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        session.working_dir = admin.working_dir.display().to_string().into();
        session.transcript.append_user_message("saved history");
        session.transcript.append_assistant_message(
            Default::default(),
            None,
            Vec::new(),
            "local".into(),
            phi_sdk::providers::ProviderApi::OpenAiCompletions,
            "test".into(),
            Default::default(),
            "stop".into(),
        );
        crate::session::storage::save_session(&session).unwrap();
        for name in ["first", "second", "third"] {
            tape.record_anchor_at_entry(
                session.id.as_str(),
                "entry",
                TapeAnchor::new(name, TapeAnchorType::Normal),
            )
            .unwrap();
        }
        let annotations = admin.rewind_annotations(session.id.as_str());
        assert_eq!(annotations.label_prefix, "startup/");
        assert_eq!(annotations.anchors.len(), 3);
        assert!(
            annotations
                .anchors
                .iter()
                .all(|anchor| anchor.session_id == session.id)
        );
        assert!(
            admin
                .rewind_annotations("another-session")
                .anchors
                .is_empty()
        );
        assert!(
            MemoryAdministration::new(None, &std::env::current_dir().unwrap())
                .rewind_annotations(session.id.as_str())
                .label_prefix
                .is_empty()
        );
        let review = admin.review(1).unwrap();
        assert_eq!(review.snapshot().len(), 1);
        let retained_id = review.snapshot()[0].id.to_string();
        admin.memory.enabled = false;
        admin.working_dir = root.join("other-agent");
        assert!(admin.review(1).is_err());
        assert!(matches!(admin.refresh(), MemoryNotice::Warning { message }
            if message.contains("Memory is disabled")));
        assert!(review.delete("missing").is_err());
        assert_eq!(review.snapshot()[0].id, retained_id);
        assert!(review.delete(&retained_id).unwrap().is_empty());
        let remaining = tape.search(Default::default()).unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.iter().all(|anchor| anchor.id != retained_id));
        assert!(!root.join("other-agent").exists());
        std::fs::write(root.join("blocked"), "fixture").unwrap();
        admin.memory.memory_dir.as_mut().unwrap().local_path =
            Some(root.join("blocked").display().to_string());
        let failed_read = admin.rewind_annotations(session.id.as_str());
        assert!(failed_read.anchors.is_empty());
        assert_eq!(failed_read.label_prefix, "startup/");
        std::fs::remove_dir_all(root).unwrap();
    }
}

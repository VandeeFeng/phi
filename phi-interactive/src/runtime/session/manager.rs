use std::path::{Path, PathBuf};

use anyhow::Context;
use phi_sdk::transcript::Transcript;
use serde::{Deserialize, Serialize};

pub(in crate::runtime) use crate::session::SavedBoundary;
use crate::session::Session;
use crate::session::discovery::{self, SessionSummary};
use crate::session::storage::{self, SavedSessionPath, SessionLock};

const RECENT_SESSION_LIMIT: usize = 50;

pub(crate) enum SavedSessionLocator<'a> {
    Id(&'a str),
    IdOrPath(&'a str),
}

#[derive(Clone, Copy)]
pub(in crate::runtime) enum SessionPersistence {
    Durable,
    InMemory,
}

impl From<bool> for SessionPersistence {
    fn from(persist: bool) -> Self {
        if persist {
            Self::Durable
        } else {
            Self::InMemory
        }
    }
}

/// Prepares Session data and maintains durable checkpoints. The SDK owns live history.
pub(crate) struct SessionManager;

impl SessionManager {
    pub(crate) fn create(
        provider: &str,
        model: &str,
        context_window: u64,
        working_dir: &Path,
    ) -> Session {
        crate::session::new(provider, model, context_window, working_dir)
    }

    pub(in crate::runtime) fn locate_saved(
        locator: SavedSessionLocator<'_>,
    ) -> anyhow::Result<SavedSessionPath> {
        match locator {
            SavedSessionLocator::Id(id) => SavedSessionPath::resolve_id(id),
            SavedSessionLocator::IdOrPath(locator) => SavedSessionPath::resolve(locator),
        }
    }

    pub(crate) fn open(locator: SavedSessionLocator<'_>) -> anyhow::Result<(Session, SessionLock)> {
        Self::locate_saved(locator)?.open()
    }

    pub(in crate::runtime) fn reserve(
        session: &Session,
        persistence: SessionPersistence,
    ) -> anyhow::Result<Option<SessionLock>> {
        (matches!(persistence, SessionPersistence::Durable)
            || storage::session_path(session).exists())
        .then(|| storage::lock_session(session))
        .transpose()
    }

    pub(in crate::runtime) fn reserve_and_save(
        session: &Session,
        persistence: SessionPersistence,
    ) -> anyhow::Result<Option<SessionLock>> {
        let lock = Self::reserve(session, persistence)?;
        Self::save_if_persistent(session, persistence)?;
        Ok(lock)
    }

    pub(in crate::runtime) fn update_checkpoint(
        session: &mut Session,
        transcript: Transcript,
        persistence: SessionPersistence,
    ) -> anyhow::Result<Option<SavedBoundary>> {
        let boundary = match persistence {
            SessionPersistence::Durable => {
                storage::save_session_with_transcript(session, &transcript)?
            }
            SessionPersistence::InMemory => None,
        };
        session.set_transcript(transcript);
        Ok(boundary)
    }

    pub(in crate::runtime) fn save_if_persistent(
        session: &Session,
        persistence: SessionPersistence,
    ) -> anyhow::Result<Option<SavedBoundary>> {
        match persistence {
            SessionPersistence::Durable => storage::save_session(session),
            SessionPersistence::InMemory => Ok(None),
        }
    }

    pub(crate) async fn export(
        session: Session,
        transcript: Transcript,
        path: Option<String>,
    ) -> anyhow::Result<PathBuf> {
        let destination = std::env::current_dir()?;
        tokio::task::spawn_blocking(move || {
            storage::export_branch(&destination, &session, transcript, path.as_deref())
        })
        .await?
    }

    pub(crate) fn read(id: &str) -> anyhow::Result<Session> {
        storage::load_session_id(id)
    }

    pub(crate) fn delete(id: &str) -> anyhow::Result<()> {
        storage::delete_session(id)
    }

    pub(in crate::runtime) fn anchor_entry(
        session: &Session,
        anchor_entry_id: &str,
    ) -> Option<String> {
        if session
            .entries
            .iter()
            .any(|entry| entry.id == anchor_entry_id && is_openable_assistant_entry(entry))
        {
            return Some(anchor_entry_id.to_string());
        }
        let mut roots = Vec::new();
        let mut children =
            std::collections::HashMap::<&str, Vec<&crate::session::TranscriptEntry>>::new();
        for entry in &session.entries {
            if let Some(parent) = entry.parent_id.as_deref() {
                children.entry(parent).or_default().push(entry);
            } else {
                roots.push(entry);
            }
        }
        let mut queue = if anchor_entry_id == session.id.as_str() {
            roots
        } else {
            children.get(anchor_entry_id).cloned().unwrap_or_default()
        };
        let mut index = 0;
        while index < queue.len() {
            let entry = queue[index];
            index += 1;
            if is_openable_assistant_entry(entry) {
                return Some(entry.id.to_string());
            }
            if let Some(descendants) = children.get(entry.id.as_str()) {
                queue.extend(descendants);
            }
        }
        None
    }

    pub(crate) fn resume_choices(
        working_dir: PathBuf,
        directory: Option<PathBuf>,
    ) -> anyhow::Result<Vec<SessionSummary>> {
        let directory = match directory {
            Some(path) => {
                let resolved = path
                    .canonicalize()
                    .with_context(|| format!("cannot access directory {}", path.display()))?;
                anyhow::ensure!(resolved.is_dir(), "not a directory: {}", path.display());
                resolved
            }
            None => working_dir,
        };
        discovery::scan_scope(&directory)
    }

    pub(crate) fn discover(working_dir: &Path, query: &str) -> anyhow::Result<Vec<SessionSummary>> {
        if query.is_empty() {
            return Self::recent(working_dir, RECENT_SESSION_LIMIT);
        }
        let mut sessions = discovery::scan_scope(working_dir)?;
        sessions.retain(|session| session.id.starts_with(query));
        Ok(sessions)
    }

    pub(crate) fn recent(working_dir: &Path, limit: usize) -> anyhow::Result<Vec<SessionSummary>> {
        let mut sessions = discovery::scan_scope(working_dir)?;
        sessions.truncate(limit);
        Ok(sessions)
    }
}

fn is_openable_assistant_entry(entry: &crate::session::TranscriptEntry) -> bool {
    let crate::session::TranscriptEntryKind::Message {
        message:
            crate::session::AgentMessage::Assistant {
                content,
                stop_reason,
                ..
            },
    } = &entry.kind
    else {
        return false;
    };
    content.iter().any(|block| {
        matches!(block, crate::session::ContentBlock::Text { text, ..  } if !text.trim().is_empty())
    }) || stop_reason == "aborted"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SaveOperation {
    Checkpoint,
    Finalization,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SaveCompletion {
    pub(crate) attempt: u64,
    pub(crate) operation: SaveOperation,
    pub(crate) attempts: u8,
    pub(crate) saved_boundary: Option<SavedBoundary>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SaveObservation {
    pub(crate) association_id: String,
    pub(crate) persistent: bool,
    pub(crate) attempt: u64,
    pub(crate) pending: Option<SaveOperation>,
    pub(crate) completed: Option<SaveCompletion>,
    pub(crate) finalization: Option<SaveCompletion>,
}

impl SaveObservation {
    pub(in crate::runtime) fn new(persistent: bool) -> Self {
        Self {
            association_id: uuid::Uuid::new_v4().to_string(),
            persistent,
            attempt: 0,
            pending: None,
            completed: None,
            finalization: None,
        }
    }

    pub(in crate::runtime) fn begin(&mut self, operation: SaveOperation) -> u64 {
        self.attempt += 1;
        self.pending = Some(operation);
        self.attempt
    }

    pub(in crate::runtime) fn complete(&mut self, completion: SaveCompletion) -> bool {
        if completion.attempt != self.attempt || self.pending != Some(completion.operation) {
            return false;
        }
        self.pending = None;
        match completion.operation {
            SaveOperation::Checkpoint => self.completed = Some(completion),
            SaveOperation::Finalization => self.finalization = Some(completion),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_choices_use_only_the_selected_directory() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let current = root.path().join("current");
        let other = root.path().join("other/project");
        let collision = root.path().join("other-project");
        let empty = root.path().join("empty");
        let file = root.path().join("file");
        std::fs::create_dir(&empty).unwrap();
        std::fs::write(&file, "").unwrap();
        let mut ids = Vec::new();
        let mut stores = std::collections::BTreeSet::new();
        for path in [&current, &other, &collision] {
            std::fs::create_dir_all(path).unwrap();
            let mut session = SessionManager::create("provider", "model", 128_000, path);
            session.transcript.reset_context(None).unwrap();
            storage::save_session(&session).unwrap();
            stores.insert(
                storage::session_path(&session)
                    .parent()
                    .unwrap()
                    .to_path_buf(),
            );
            ids.push(session.id.clone());
        }
        assert_eq!(stores.len(), 2, "two directories share a storage key");
        let choices = |directory| SessionManager::resume_choices(current.clone(), directory);
        for (directory, id) in [(None, &ids[0]), (Some(other.join("../project")), &ids[1])] {
            let summaries = choices(directory).unwrap();
            assert_eq!(summaries.len(), 1);
            assert_eq!(&summaries[0].id, id);
        }
        assert!(choices(Some(empty)).unwrap().is_empty());
        assert!(choices(Some(file)).is_err());
        assert!(choices(Some(root.path().join("missing"))).is_err());
        for path in stores {
            std::fs::remove_dir_all(path).unwrap();
        }
    }

    #[test]
    fn pending_retains_failure_and_stale_completion_cannot_clear_it() {
        let mut observation = SaveObservation::new(true);
        let first = observation.begin(SaveOperation::Checkpoint);
        let failed = SaveCompletion {
            attempt: first,
            operation: SaveOperation::Checkpoint,
            attempts: 2,
            saved_boundary: None,
            error: Some("save failed".into()),
        };
        observation.complete(failed.clone());
        let retry = observation.begin(SaveOperation::Checkpoint);
        observation.complete(SaveCompletion {
            error: None,
            ..failed.clone()
        });
        assert_eq!(observation.completed, Some(failed));
        assert_eq!(observation.pending, Some(SaveOperation::Checkpoint));
        observation.complete(SaveCompletion {
            attempt: retry,
            operation: SaveOperation::Checkpoint,
            attempts: 1,
            saved_boundary: Some(SavedBoundary {
                leaf_id: None,
                entry_count: 0,
            }),
            error: None,
        });
        assert!(observation.completed.as_ref().unwrap().error.is_none());
        assert!(observation.pending.is_none());
        assert_ne!(
            observation.association_id,
            SaveObservation::new(true).association_id
        );
    }
}

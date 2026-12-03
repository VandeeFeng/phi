//! Durable application Session envelope, file policy, discovery, locks and JSONL storage.
//! Application runtime coordinates live associations/checkpoints; SDK owns canonical live history.
//! Saved data remains independently readable without preparing an Agent runtime.

pub(crate) mod discovery;
mod file_lock;
mod journal;
mod model;
pub mod storage;
pub(crate) mod workflow;

pub(crate) use model::default_switch;

pub(crate) fn new(
    provider: &str,
    model: &str,
    context_window: u64,
    working_dir: &std::path::Path,
) -> Session {
    Session {
        transcript: phi_sdk::transcript::Transcript::new(),
        name: "".into(),
        context_window,
        model: model.into(),
        thinking_level: None,
        current_switch: default_switch(),
        provider: provider.into(),
        working_dir: working_dir.to_string_lossy().as_ref().into(),
        task_list_id: None,
        agent_kind: phi_sdk::agents::AgentKind::Master,
        definition: None,
        startup_agent: None,
        alias: None,
        sidechain: None,
        children: Vec::new(),
        workflow_run_ids: Vec::new(),
        permission_allowlist: Vec::new(),
        total_estimated_tokens: 0,
    }
}
pub use model::*;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SavedBoundary {
    pub(crate) leaf_id: Option<String>,
    pub(crate) entry_count: usize,
}

impl SavedBoundary {
    fn from_transcript(transcript: &phi_sdk::transcript::Transcript) -> Self {
        Self {
            leaf_id: transcript.entries.last().map(|entry| entry.id.to_string()),
            entry_count: transcript.entries.len(),
        }
    }
}

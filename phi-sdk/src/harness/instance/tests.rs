mod bash;
mod execution;
mod interruption;
mod observation;
mod progress;
mod runtime;
mod teammate;

use crate::core::event::{AgentEvent, PhiEvent};
use crate::core::interaction::{InteractionResponse, PermissionDecision};
use crate::core::turn::TurnPrompt;
use crate::factory::{Phi, PhiRuntimeServices};
use crate::harness::instance::builder::AgentInstanceCandidate;
use crate::harness::instance::handle::{
    AgentInstance, AgentInstanceError, AgentInstanceEvent, AgentInstanceStatus, EVENT_CAPACITY,
    PhiStreamError, SubmissionDispatch, SubmissionDisposition, snapshot_is_current,
};
use crate::models::{ModelCatalog, ModelCost, ModelDescriptor, ModelInput};
use crate::permission::command::CommandPermissionRequest;
use crate::permission::{Action, PermissionConfig, ToolPerm};
use crate::provider::ProviderApi;
use crate::transcript::Transcript;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot};

fn tool_failure_text<'a>(
    id: &str,
    continuation: &'a serde_json::Value,
    transcript: &Transcript,
    events: &[AgentInstanceEvent],
) -> &'a str {
    use crate::transcript::{AgentMessage, ContentBlock, TranscriptEntryKind};

    let message = continuation["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["tool_call_id"] == id)
        .unwrap_or_else(|| panic!("Missing provider tool result: {id}"));
    let output = message["content"].as_str().unwrap();
    assert!(events.iter().any(|event| matches!(event,
        AgentInstanceEvent::Phi(envelope) if matches!(&envelope.event,
            PhiEvent::ToolCallFinished { id: event_id, output: displayed, is_error: true, details: None }
                if event_id == id && displayed == output)
    )), "Missing matching failed UI event: {id}");
    assert!(transcript.entries.iter().any(|entry| matches!(&entry.kind,
        TranscriptEntryKind::Message { message: AgentMessage::ToolResult { tool_call_id, is_error: true, content, .. } }
            if tool_call_id.as_str() == id && matches!(content.as_slice(), [ContentBlock::Text { text, .. }] if text.as_str() == output)
    )), "Missing matching failed Transcript result: {id}");
    output
}

pub(super) fn test_catalog() -> Arc<ModelCatalog> {
    let descriptor = ModelDescriptor {
        provider: "openai-codex".to_string(),
        id: "gpt-5.6-sol".to_string(),
        name: "GPT-5.6-Sol".to_string(),
        api: ProviderApi::OpenAiCodexResponses,
        reasoning: true,
        thinking_level_map: Default::default(),
        input: vec![ModelInput::Text],
        input_limits: None,
        context_window: 272_000,
        max_output_tokens: 128_000,
        cost: ModelCost::default(),
    };
    Arc::new(ModelCatalog::for_test_model(descriptor).unwrap())
}

async fn test_prepare_agent_instance_with_transcript(
    transcript: Option<Transcript>,
    delegated_child: bool,
) -> AgentInstanceCandidate {
    let phi = Phi::builder()
        .model(crate::models::test_model("openai-codex", "gpt-5.6-sol"))
        .no_tools(true)
        .build()
        .unwrap()
        .with_runtime_services(PhiRuntimeServices::new().model_catalog(test_catalog()));
    let mut builder = phi.agent_instance_builder();
    if let Some(transcript) = transcript {
        builder = builder.transcript(transcript);
    }
    if delegated_child {
        builder = builder.delegated_child();
    }
    builder.build().await.unwrap()
}

pub(super) async fn test_client() -> AgentInstanceCandidate {
    test_prepare_agent_instance_with_transcript(None, false).await
}

async fn test_instance() -> AgentInstance {
    AgentInstance::spawn(test_client().await)
}

async fn test_running_instance() -> (AgentInstance, mpsc::Sender<AgentEvent>) {
    let mut state = test_client().await;
    let events = state.install_test_main_run("active-turn");
    (AgentInstance::spawn(state), events)
}

async fn wait_for_status(instance: &AgentInstance, expected: AgentInstanceStatus) {
    let mut snapshots = instance.subscribe_snapshots();
    tokio::time::timeout(Duration::from_secs(1), async {
        while snapshots.snapshot().status != expected {
            snapshots.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
}

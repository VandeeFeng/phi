use super::*;
use crate::agent::tools::BashTool;
use crate::harness::instance::bash::{
    BashCompletion, BashExecution, BashExecutions, BashLifetime, BashMode, BashOutcome, BashStatus,
    BashStopReason, ShellRun,
};
use rig::tool::Tool;

const BASH_EXECUTION_EVENT: &str = "phi_sdk.bash_execution";
const BASH_FEEDBACK_EVENT: &str = "phi_sdk.bash_feedback";

#[derive(serde::Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum BashReceipt {
    BackgroundStarted {
        execution_id: String,
        #[serde(default)]
        completion: BashCompletion,
    },
}

impl AgentInstanceState {
    pub(super) fn recover_bash_history(&mut self) {
        use crate::transcript::{AgentMessage, ContentBlock, TranscriptEntryKind};
        let mut executions = std::collections::HashMap::new();
        let mut delivered = std::collections::HashSet::new();
        for (position, entry) in self.transcript.current_branch().into_iter().enumerate() {
            if matches!(entry.kind, TranscriptEntryKind::Reset { .. }) {
                executions.clear();
                delivered.clear();
                continue;
            }
            if let TranscriptEntryKind::Message {
                message:
                    AgentMessage::ToolResult {
                        tool_call_id,
                        tool_name,
                        content,
                        is_error: false,
                        details,
                        ..
                    },
            } = &entry.kind
                && tool_name == BashTool::NAME
                && details
                    .as_ref()
                    .is_none_or(|details| details.output.is_none())
                && let [ContentBlock::Text { text, .. }] = content.as_slice()
                && let Ok(BashReceipt::BackgroundStarted {
                    execution_id,
                    completion,
                }) = serde_json::from_str(text)
            {
                executions.entry(execution_id.clone()).or_insert_with(|| {
                    (
                        position,
                        BashExecution {
                            id: execution_id,
                            turn_id: String::new(),
                            tool_call_id: tool_call_id.to_string(),
                            command: String::new(),
                            mode: BashMode::Background,
                            completion,
                            status: BashStatus::Running,
                            output_path: None,
                            exit_code: None,
                            error: None,
                        },
                    )
                });
            }
            if let TranscriptEntryKind::Event { name, data } = &entry.kind {
                if name == BASH_EXECUTION_EVENT {
                    if let Ok(execution) = serde_json::from_value::<BashExecution>(data.clone()) {
                        executions.insert(execution.id.clone(), (position, execution));
                    }
                } else if name == BASH_FEEDBACK_EVENT
                    && let Some(id) = data["execution_id"].as_str()
                {
                    delivered.insert(id.to_owned());
                }
            }
        }
        let mut unresolved = executions
            .into_values()
            .filter(|(_, execution)| {
                execution.mode == BashMode::Background && !delivered.contains(&execution.id)
            })
            .collect::<Vec<_>>();
        unresolved.sort_by_key(|(position, _)| *position);
        for (_, execution) in unresolved {
            let state = if execution.status == BashStatus::Running {
                "Its terminal outcome is unknown to this runtime; a historical launch receipt is not evidence that it is still running."
            } else {
                "Its terminal state was recorded, but its result was not delivered to the model."
            };
            let prompt = format!(
                "{AUTOMATED_FEEDBACK_NOTICE}\n\nBackground Bash execution from a previous Agent runtime. {state} This execution is not managed by the current runtime.\n\n{}",
                serde_json::json!({
                    "execution_id": execution.id,
                    "tool_call_id": execution.tool_call_id,
                    "status": if execution.status == BashStatus::Running {
                        serde_json::json!("unknown")
                    } else {
                        serde_json::json!(execution.status)
                    },
                    "command": (!execution.command.is_empty()).then_some(&execution.command),
                    "output_path": execution.output_path,
                    "exit_code": execution.exit_code,
                    "error": execution.error,
                }),
            );
            self.transcript.append_agent_message(&prompt);
            record_bash_feedback(&mut self.transcript, &execution.id);
        }
    }

    fn record_bash_changes(&mut self) {
        for execution in self.bash_executions.take_changes() {
            self.transcript
                .append_entry(crate::transcript::TranscriptEntryKind::Event {
                    name: BASH_EXECUTION_EVENT.into(),
                    data: serde_json::to_value(execution).expect("serializable Bash execution"),
                });
        }
    }

    pub(crate) fn set_bash_owner_mode(&mut self, mode: DelegationMode) {
        self.bash_owner_mode = mode;
    }

    pub(crate) fn bash_cleanup_pending(&self) -> bool {
        self.bash_owner_mode == DelegationMode::Foreground && self.bash_executions.has_running()
    }

    pub(crate) fn take_bash_timing_events(&mut self) -> Vec<PhiEventEnvelope> {
        let events = self.bash_executions.take_timing_events();
        self.project_phi_events(events)
    }

    pub(crate) fn poll_bash(&mut self) {
        self.bash_executions.poll();
        self.record_bash_control_outcomes();
        if self.bash_owner_mode == DelegationMode::Foreground && self.can_start_main() {
            self.bash_executions.cancel_all();
            self.bash_executions.discard_outcomes();
        }
    }

    pub(in crate::harness::instance) fn subscribe_bash_output(
        &self,
    ) -> super::super::bash::BashOutputSubscription {
        self.bash_executions.subscribe_output()
    }

    pub(crate) fn bash_executions(&self) -> Vec<BashExecution> {
        self.bash_executions.snapshots()
    }

    pub(in crate::harness::instance) fn read_bash_output(&self, id: &str) -> Option<String> {
        self.bash_executions.read_output(id)
    }

    pub(crate) fn start_shell(
        &mut self,
        executable: std::ffi::OsString,
        description: String,
    ) -> Result<ShellRun, AgentInstanceError> {
        if description.trim().is_empty() {
            return Err(bash_error("empty shell command".into()));
        }
        let mut command = tokio::process::Command::new(executable);
        command
            .current_dir(self.working_dir())
            .arg("-c")
            .arg(&description);
        self.bash_executions
            .start_shell(
                command,
                description,
                crate::core::event::CoreEventScope {
                    session_id: Some(self.transcript.id.clone()),
                    ..Default::default()
                },
            )
            .map_err(bash_error)
    }

    pub(crate) fn background_bash(
        &mut self,
        id: &str,
        completion: Option<BashCompletion>,
    ) -> Result<BashExecution, AgentInstanceError> {
        let result = self
            .bash_executions
            .background(id, completion)
            .map_err(bash_error);
        self.record_bash_changes();
        result
    }

    pub(in crate::harness::instance) fn stop_shell(&mut self, id: &str) {
        self.bash_executions.stop_shell(id);
    }

    pub(crate) fn stop_bash(&mut self, id: &str) -> Result<(), AgentInstanceError> {
        self.bash_executions.stop(id).map_err(bash_error)
    }

    pub(crate) async fn shutdown_bash(&mut self) {
        let outcomes = self.bash_executions.shutdown().await;
        self.record_bash_changes();
        self.commit_bash_control_outcomes(outcomes);
    }

    pub(super) fn service_bash_requests(&mut self) {
        while let Some(mut request) = self
            .generation
            .bash_requests
            .as_mut()
            .and_then(|receiver| receiver.try_recv().ok())
        {
            if request.reply.is_closed() {
                continue;
            }
            if let Err(error) = self.validate_tool_scope(&request.scope) {
                let _ = request
                    .reply
                    .send(Err(crate::agent::tools::ToolError::Msg(error)));
                continue;
            }
            request.lifetime = if self
                .generation
                .child_factory
                .runtime_services
                .interactive_enabled()
            {
                BashLifetime::Interactive
            } else {
                BashLifetime::Unattended
            };
            self.bash_executions.start(request);
        }
    }

    pub(super) fn record_bash_control_outcomes(&mut self) {
        self.record_bash_changes();
        let outcomes = self.bash_executions.take_control_outcomes();
        self.commit_bash_control_outcomes(outcomes);
        if self.can_start_main() {
            let passive = self.bash_executions.take_passive_outcomes();
            commit_bash_outcomes(&mut self.transcript, passive, &self.bash_executions);
        }
    }

    fn commit_bash_control_outcomes(&mut self, outcomes: std::collections::VecDeque<BashOutcome>) {
        commit_bash_outcomes(
            &mut self.transcript,
            outcomes
                .into_iter()
                .filter(|outcome| {
                    matches!(outcome.stop_reason, Some(BashStopReason::UserCancelled))
                })
                .collect(),
            &self.bash_executions,
        );
    }

    pub(super) fn start_next_bash_outcome(&mut self) -> Result<bool, PhiTurnError> {
        self.record_bash_control_outcomes();
        let (batch, running_ids) = self.bash_executions.prepare_feedback_batch();
        if batch.is_empty() {
            return Ok(false);
        }
        let prompt = bash_outcomes_prompt(batch, running_ids);
        let Poll::Ready(result) = self.start_internal_turn(prompt) else {
            return Ok(true);
        };
        for outcome in self.bash_executions.take_feedback_batch() {
            record_bash_feedback(&mut self.transcript, &outcome.execution.id);
        }
        result?;
        Ok(true)
    }
}

pub(super) fn commit_bash_outcomes(
    transcript: &mut Transcript,
    outcomes: std::collections::VecDeque<BashOutcome>,
    executions: &BashExecutions,
) {
    if outcomes.is_empty() {
        return;
    }
    transcript.append_agent_message(&bash_outcomes_prompt(
        &outcomes,
        &executions.running_background_ids(),
    ));
    for outcome in outcomes {
        record_bash_feedback(transcript, &outcome.execution.id);
    }
}

fn record_bash_feedback(transcript: &mut Transcript, id: &str) {
    transcript.append_entry(crate::transcript::TranscriptEntryKind::Event {
        name: BASH_FEEDBACK_EVENT.into(),
        data: serde_json::json!({ "execution_id": id }),
    });
}

fn bash_outcomes_prompt(
    outcomes: &std::collections::VecDeque<BashOutcome>,
    running_ids: &[String],
) -> String {
    outcomes
        .iter()
        .map(|outcome| bash_outcome_prompt(outcome, running_ids))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn bash_outcome_prompt(outcome: &BashOutcome, running_ids: &[String]) -> String {
    format!(
        "{AUTOMATED_FEEDBACK_NOTICE}\n\nBash execution outcome.\n\n{}",
        serde_json::json!({
            "execution_id": outcome.execution.id,
            "tool_call_id": outcome.execution.tool_call_id,
            "status": outcome.execution.status,
            "completion": outcome.execution.completion,
            "stop_reason": outcome.stop_reason,
            "command": outcome.execution.command,
            "output_path": outcome.execution.output_path,
            "exit_code": outcome.execution.exit_code,
            "error": outcome.execution.error,
            "output": outcome.output,
            "background_execution_list": running_ids,
        }),
    )
}

fn bash_error(message: String) -> AgentInstanceError {
    AgentInstanceError::Operation {
        source: anyhow::anyhow!(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::instance::bash::{BashReply, BashRequest};
    use crate::sandbox::Sandbox;
    use std::time::Duration;

    #[tokio::test]
    async fn failed_feedback_preserves_bash_completion() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut state = super::super::tests::test_client().await;
        let calls = Arc::new(AtomicUsize::new(0));
        state
            .generation
            .hooks
            .register_hook(crate::hooks::Hook::prompt_context({
                let calls = calls.clone();
                move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { Err(crate::hooks::HookError::new("context unavailable")) }
                }
            }));
        let (reply, result) = tokio::sync::oneshot::channel();
        state.bash_executions.start(BashRequest {
            command: Sandbox::new(false, std::path::Path::new("/tmp"))
                .unwrap()
                .wrap_command("printf terminal-output"),
            description: "terminal output".into(),
            scope: CoreEventScope {
                turn_id: Some("turn".into()),
                parent_tool_call_id: Some("call".into()),
                ..Default::default()
            },
            mode: BashMode::Background,
            completion: BashCompletion::Resume,
            timeout: None,
            lifetime: BashLifetime::Interactive,
            reply,
        });
        let instance =
            crate::harness::instance::AgentInstance::spawn(AgentInstanceCandidate { state });
        let timeout = Duration::from_secs(5);
        let BashReply::Background(execution) = tokio::time::timeout(timeout, result)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        else {
            panic!("expected background receipt");
        };
        let settled = tokio::time::timeout(timeout, instance.wait_for_quiescence(None)).await;
        instance.stop().await.unwrap();
        let view = settled
            .expect("failed Bash feedback never settled")
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            view.snapshot
                .latest_error
                .as_ref()
                .unwrap()
                .message
                .contains("context unavailable")
        );
        let transcript = &view.transcript;
        assert!(transcript.entries.iter().any(|entry| matches!(
            &entry.kind,
            crate::transcript::TranscriptEntryKind::Event { name, data }
                if name == BASH_EXECUTION_EVENT && data["id"] == execution.id
                    && data["status"] == "completed" && data["exit_code"] == 0
        )));
        assert_eq!(
            transcript
                .entries
                .iter()
                .filter(|entry| matches!(
                    &entry.kind,
                    crate::transcript::TranscriptEntryKind::Event { name, data }
                        if name == BASH_FEEDBACK_EVENT && data["execution_id"] == execution.id
                ))
                .count(),
            1
        );
        let failures = transcript
            .entries
            .iter()
            .filter_map(|entry| match &entry.kind {
                crate::transcript::TranscriptEntryKind::Event { name, data }
                    if name == INTERNAL_FEEDBACK_FAILURE_EVENT =>
                {
                    Some(data)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(failures.len(), 1);
        assert!(
            failures[0]["prompt"]
                .as_str()
                .unwrap()
                .contains("terminal-output")
        );
        assert!(
            failures[0]["error"]
                .as_str()
                .unwrap()
                .contains("context unavailable")
        );
        assert!(
            crate::context::convert_history(transcript)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn running_bash_spill_is_recoverable() {
        let mut state = super::super::tests::test_client().await;
        state.set_bash_owner_mode(DelegationMode::Background);
        let root = std::env::temp_dir().join(format!("phi-bash-recovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let (reply, mut result) = tokio::sync::oneshot::channel();
        state.bash_executions.start(BashRequest {
            command: Sandbox::new(false, &root).unwrap().wrap_command(
                "until test -f release; do sleep 0.02; done; printf '%060000d' 0; sleep 30",
            ),
            description: "gated output".into(),
            scope: CoreEventScope {
                turn_id: Some("turn".into()),
                parent_tool_call_id: Some("call".into()),
                ..Default::default()
            },
            mode: BashMode::Background,
            completion: BashCompletion::Passive,
            timeout: None,
            lifetime: BashLifetime::Interactive,
            reply,
        });
        let timeout = Duration::from_secs(5);
        let receipt = tokio::time::timeout(timeout, async {
            loop {
                state.poll_bash();
                if let Ok(reply) = result.try_recv() {
                    break reply.unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let BashReply::Background(execution) = receipt else {
            panic!("expected background receipt");
        };
        assert!(execution.output_path.is_none());
        std::fs::write(root.join("release"), "").unwrap();
        let running = tokio::time::timeout(timeout, async {
            loop {
                state.poll_bash();
                if let Some(view) = state
                    .bash_executions()
                    .into_iter()
                    .find(|view| view.id == execution.id && view.output_path.is_some())
                {
                    break view;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let checkpoint = serde_json::to_value(&state.transcript).unwrap();
        state.shutdown_bash().await;
        let path = running.output_path.unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(running.status, BashStatus::Running);

        let mut restored = super::super::tests::test_client().await;
        restored.transcript = serde_json::from_value(checkpoint).unwrap();
        let original_count = restored.transcript.entries.len();
        restored.recover_bash_history();
        let feedback =
            serde_json::to_string(&restored.transcript.entries[original_count..]).unwrap();
        assert!(feedback.contains("terminal outcome is unknown"));
        assert!(feedback.contains(path.to_str().unwrap()), "{feedback}");
        assert!(restored.bash_executions().is_empty());
    }

    #[tokio::test]
    async fn shutdown_preserves_user_cancellation_without_waking() {
        for user_cancelled in [false, true] {
            let mut state = super::super::tests::test_client().await;
            let (reply, mut result) = tokio::sync::oneshot::channel();
            state.bash_executions.start(BashRequest {
                command: Sandbox::new(false, std::path::Path::new("/tmp"))
                    .unwrap()
                    .wrap_command("sleep 30"),
                description: "sleep 30".into(),
                scope: CoreEventScope {
                    turn_id: Some("turn".into()),
                    parent_tool_call_id: Some("call".into()),
                    ..Default::default()
                },
                mode: BashMode::Background,
                completion: BashCompletion::Resume,
                timeout: None,
                lifetime: BashLifetime::Interactive,
                reply,
            });
            let execution = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    state.bash_executions.poll();
                    if let Ok(reply) = result.try_recv() {
                        let BashReply::Background(execution) = reply.unwrap() else {
                            panic!("expected background receipt")
                        };
                        break execution;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            if user_cancelled {
                state.stop_bash(&execution.id).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(5), state.shutdown_bash())
                .await
                .unwrap();
            let history = serde_json::to_string(&state.transcript).unwrap();
            assert_eq!(history.contains("user_cancelled"), user_cancelled);
            assert_eq!(history.contains("phi_sdk.bash_feedback"), user_cancelled);
            assert!(state.can_start_main());
            assert!(!state.bash_executions.pending());
            state.shutdown_bash().await;
            assert_eq!(serde_json::to_string(&state.transcript).unwrap(), history);
        }
    }
}

use super::*;
use crate::agent_instance::{BashCompletion, BashMode, BashStatus};
use crate::core::lifecycle::UserPromptSubmitSource;
use crate::harness::tests::support::{instance_for_provider, mock_provider};
use serde_json::json;
use tokio::net::TcpListener;

fn bash_lifecycle(transcript: &Transcript, id: &str) -> Vec<BashStatus> {
    transcript
        .current_branch()
        .iter()
        .filter_map(|entry| {
            let crate::transcript::TranscriptEntryKind::Event { name, data } = &entry.kind else {
                return None;
            };
            if name != "phi_sdk.bash_execution" || data["id"] != id {
                return None;
            }
            Some(serde_json::from_value(data["status"].clone()).unwrap())
        })
        .collect()
}

#[tokio::test]
async fn bash_spawn_failure_reaches_model_and_ui() {
    let root =
        std::path::Path::new("/tmp").join(format!("phi-bash-spawn-{}", uuid::Uuid::new_v4()));
    let working_dir = root.join("work");
    std::fs::create_dir_all(&working_dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = instance_for_provider(&root, listener.local_addr().unwrap(), false).await;
    let services = fixture
        .phi
        .runtime_services
        .clone()
        .sandbox(crate::sandbox::Sandbox::new(false, &working_dir).unwrap())
        .permission_policy(
            PermissionConfig {
                bash: Some(ToolPerm::Simple(Action::Allow)),
                ..Default::default()
            },
            Some(working_dir.clone()),
        );
    let candidate = fixture
        .phi
        .clone()
        .with_runtime_services(services)
        .agent_instance_builder()
        .working_dir(working_dir.clone())
        .build()
        .await
        .unwrap();
    let instance = fixture.manager.register_agent(candidate).unwrap();
    let mut events = instance.subscribe();
    let (requests, mut received) = mpsc::unbounded_channel();
    let server = tokio::spawn(mock_provider(listener, requests, move |request| {
        let choice = if request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool")
        {
            json!({"delta": {"content": "done"}, "finish_reason": "stop"})
        } else {
            std::fs::remove_dir(&working_dir).unwrap();
            json!({"delta": {"tool_calls": [{"index": 0, "id": "failed-spawn", "type": "function", "function": {
                "name": "Bash", "arguments": json!({"command": "true"}).to_string()
            }}]}, "finish_reason": "tool_calls"})
        };
        json!({"id": "spawn-test", "model": "test", "choices": [choice]})
    }));
    instance
        .submit(TurnPrompt {
            prompt: "run command".into(),
            source: UserPromptSubmitSource::Sdk,
            injected_context: Vec::new(),
            images: Vec::new(),
            tool_policy: Default::default(),
        })
        .await
        .unwrap();
    let view = tokio::time::timeout(Duration::from_secs(10), instance.wait_for_quiescence(None))
        .await
        .unwrap()
        .unwrap();
    received.try_recv().unwrap();
    let continuation = received.try_recv().unwrap();
    let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    fixture.manager.shutdown().await.unwrap();
    server.abort();
    std::fs::remove_dir_all(root).unwrap();

    let output = tool_failure_text("failed-spawn", &continuation, &view.transcript, &events);
    assert!(
        output.starts_with("Could not start Bash process"),
        "{output}"
    );
}

#[tokio::test]
async fn bash_timing_excludes_permission_waiting_and_unstarted_calls() {
    use crate::interaction::{InteractionResponse, PermissionDecision};
    use crate::permission::{Action, PermissionConfig, ToolPerm};
    use crate::transcript::{AgentMessage, ContentBlock, TranscriptEntryKind};

    for (decision, expected) in [
        (Some(PermissionDecision::AllowOnce), None),
        (
            Some(PermissionDecision::Deny),
            Some("Permission denied by user"),
        ),
        (
            Some(PermissionDecision::Cancel),
            Some("Tool call cancelled by user"),
        ),
        (None, None),
    ] {
        let root = std::path::PathBuf::from("/tmp")
            .join(format!("phi-bash-timing-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = instance_for_provider(&root, listener.local_addr().unwrap(), false).await;
        let services = fixture
            .phi
            .runtime_services
            .clone()
            .permission_policy(
                PermissionConfig {
                    bash: Some(ToolPerm::Simple(Action::Ask)),
                    ..Default::default()
                },
                Some(root.clone()),
            )
            .interactive(true);
        let candidate = fixture
            .phi
            .clone()
            .with_runtime_services(services)
            .agent_instance_builder()
            .working_dir(root.clone())
            .build()
            .await
            .unwrap();
        let instance = fixture.manager.register_agent(candidate).unwrap();
        let mut events = instance.subscribe();
        let mut snapshots = instance.subscribe_snapshots();
        let (requests, mut received) = mpsc::unbounded_channel();
        let server = tokio::spawn(mock_provider(listener, requests, |request| {
            let tool_called = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "tool");
            let (delta, reason) = if tool_called {
                (json!({"content":"done"}), "stop")
            } else {
                (
                    json!({"tool_calls":[{"index":0,"id":"timed-bash","type":"function","function":{
                        "name":"Bash","arguments":json!({"command":"printf ready; deadline=$((SECONDS + 5)); while ! test -f release; do (( SECONDS < deadline )) || exit 124; sleep 0.05; done"}).to_string()
                    }}]}),
                    "tool_calls",
                )
            };
            json!({"id":"timing","model":"test","choices":[{"delta":delta,"finish_reason":reason}]})
        }));
        instance
            .submit(TurnPrompt {
                prompt: "run command".into(),
                source: UserPromptSubmitSource::Sdk,
                tool_policy: Default::default(),
                injected_context: Vec::new(),
                images: Vec::new(),
            })
            .await
            .unwrap();
        let waiting = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = snapshots.changed().await.unwrap();
                if !snapshot.pending_interactions.is_empty() {
                    break snapshot;
                }
            }
        })
        .await
        .unwrap();
        assert!(waiting.bash_executions.is_empty());
        assert!(waiting.live_run.unwrap().tool.unwrap().started_at.is_none());
        let request = waiting.pending_interactions.into_iter().next().unwrap();
        let approved_at = chrono::Utc::now();
        if let Some(decision) = &decision {
            instance
                .respond_interaction(
                    request.request_id,
                    InteractionResponse::Permission(decision.clone()),
                )
                .await
                .unwrap();
            if matches!(decision, PermissionDecision::AllowOnce) {
                let running = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let snapshot = snapshots.changed().await.unwrap();
                        if !snapshot.bash_executions.is_empty() {
                            break snapshot;
                        }
                    }
                })
                .await
                .unwrap();
                let tool = running.live_run.unwrap().tool.unwrap();
                assert!(
                    tool.started_at
                        .is_some_and(|started| started >= approved_at)
                );
                instance.abort().await.unwrap();
            }
        } else {
            instance.abort().await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), instance.wait_for_quiescence(None))
            .await
            .unwrap()
            .unwrap();
        let timings = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                AgentInstanceEvent::Phi(crate::PhiEventEnvelope {
                    event:
                        crate::PhiEvent::ToolExecutionTiming {
                            id,
                            started_at,
                            duration_ms,
                        },
                    ..
                }) => Some((id, started_at, duration_ms)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if matches!(decision, Some(PermissionDecision::AllowOnce)) {
            assert_eq!(timings.len(), 2);
            assert!(timings[0].1 >= approved_at);
            assert_eq!(timings[0].0, timings[1].0);
            assert_eq!(timings[0].1, timings[1].1);
            assert!(timings[0].2.is_none());
            assert!(timings[1].2.is_some());
        } else {
            assert!(timings.is_empty());
        }
        if let Some(expected) = expected {
            let transcript = instance.transcript().await.unwrap();
            assert!(transcript.entries.iter().any(|entry| matches!(
                &entry.kind,
                TranscriptEntryKind::Message {
                    message: AgentMessage::ToolResult { tool_call_id, is_error: true, content, .. }
                } if tool_call_id.as_str() == "timed-bash" && matches!(content.as_slice(),
                    [ContentBlock::Text { text, .. }] if text.as_str() == expected)
            )));
            assert!(
                std::iter::from_fn(|| received.try_recv().ok()).any(|request| {
                    request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|message| {
                            message["role"] == "tool"
                                && message["tool_call_id"] == "timed-bash"
                                && message["content"] == expected
                        })
                })
            );
        }
        fixture.manager.shutdown().await.unwrap();
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn restored_bash_history_is_passive_and_idempotent() {
    use crate::harness::instance::bash::BashExecution;
    use crate::transcript::{AgentMessage, TranscriptEntryKind};

    for (status, lifecycle_recorded) in [
        (BashStatus::Running, false),
        (BashStatus::Running, true),
        (BashStatus::Completed, true),
        (BashStatus::Failed, true),
        (BashStatus::Stopped, true),
    ] {
        for delivered in [false, true] {
            let mut transcript = Transcript::new();
            transcript.append_user_message("run background work");
            let execution = BashExecution {
                id: "old-execution".into(),
                turn_id: "old-turn".into(),
                tool_call_id: "old-call".into(),
                command: "printf result".into(),
                mode: BashMode::Background,
                completion: Default::default(),
                status,
                output_path: None,
                exit_code: (status == BashStatus::Completed).then_some(0),
                error: None,
            };
            transcript.append_entry(TranscriptEntryKind::Message {
                message: AgentMessage::ToolResult {
                    tool_call_id: execution.tool_call_id.clone().into(),
                    provider_call_id: None,
                    provider_item_id: None,
                    tool_name: "Bash".into(),
                    content: vec![crate::transcript::ContentBlock::Text {
                        metadata: None,
                        text: json!({ "status": "background_started", "execution_id": execution.id, "completion": execution.completion })
                        .to_string()
                        .into(),
                    }],
                    is_error: false,
                    details: None,
                },
            });
            if lifecycle_recorded {
                transcript.append_entry(TranscriptEntryKind::Event {
                    name: "phi_sdk.bash_execution".into(),
                    data: serde_json::to_value(&execution).unwrap(),
                });
            }
            if delivered {
                transcript.append_entry(TranscriptEntryKind::Event {
                    name: "phi_sdk.bash_feedback".into(),
                    data: json!({"execution_id": execution.id}),
                });
            }
            let original = serde_json::to_value(&transcript.entries).unwrap();
            let original_count = transcript.entries.len();
            let instance = AgentInstance::spawn(
                test_prepare_agent_instance_with_transcript(Some(transcript), false).await,
            );
            let view = instance.wait_for_quiescence(None).await.unwrap();
            assert_eq!(view.snapshot.status, AgentInstanceStatus::Idle);
            assert!(view.snapshot.bash_executions.is_empty());
            assert!(view.pending_submission_ids.is_empty());
            assert_eq!(
                serde_json::to_value(&view.transcript.entries[..original_count]).unwrap(),
                original
            );
            let feedback = view.transcript.entries[original_count..]
                .iter()
                .filter_map(|entry| match &entry.kind {
                    TranscriptEntryKind::Message {
                        message: AgentMessage::Agent { content },
                    } => Some(serde_json::to_string(content).unwrap()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(feedback.len(), usize::from(!delivered));
            if !delivered {
                assert!(feedback[0].contains("not human input or approval"));
                assert!(feedback[0].contains("old-execution"));
                assert!(feedback[0].contains("not managed by the current runtime"));
                assert_eq!(
                    feedback[0].contains("terminal outcome is unknown"),
                    status == BashStatus::Running
                );
            }
            instance.stop().await.unwrap();
            let restored = AgentInstance::spawn(
                test_prepare_agent_instance_with_transcript(
                    Some(
                        serde_json::from_value(serde_json::to_value(&view.transcript).unwrap())
                            .unwrap(),
                    ),
                    false,
                )
                .await,
            );
            assert_eq!(
                serde_json::to_value(restored.transcript().await.unwrap()).unwrap(),
                serde_json::to_value(view.transcript).unwrap()
            );
            restored.stop().await.unwrap();
        }
    }
}

#[tokio::test]
async fn restored_bash_history_respects_selected_branch_and_reset() {
    use crate::transcript::TranscriptEntryKind;
    for boundary in ["unselected", "sibling_feedback", "compaction", "reset"] {
        let mut transcript = Transcript::new();
        transcript.append_user_message("original work");
        let root = transcript.leaf_id.clone().unwrap();
        let execution = transcript.append_entry(TranscriptEntryKind::Event {
            name: "phi_sdk.bash_execution".into(),
            data: json!({ "id": "old-execution", "turn_id": "old-turn", "tool_call_id": "old-call",
                "command": "printf result", "mode": "background", "status": "running",
                "exit_code": null, "error": null }),
        });
        match boundary {
            "unselected" => {
                transcript.select_branch(Some(&root)).unwrap();
                transcript.append_user_message("different work");
            }
            "sibling_feedback" => {
                transcript.append_entry(TranscriptEntryKind::Event {
                    name: "phi_sdk.bash_feedback".into(),
                    data: json!({ "execution_id": "old-execution" }),
                });
                transcript.select_branch(Some(&execution)).unwrap();
                transcript.append_user_message("different branch");
            }
            "compaction" => {
                transcript.append_user_message("later work");
                let head = transcript.leaf_id.clone().unwrap();
                transcript.compress("previous work".into(), &head).unwrap();
            }
            "reset" => {
                transcript.reset_context(None).unwrap();
            }
            _ => unreachable!(),
        }
        let original = transcript.entries.len();
        let instance = AgentInstance::spawn(
            test_prepare_agent_instance_with_transcript(Some(transcript), false).await,
        );
        let transcript = instance.transcript().await.unwrap();
        assert_eq!(
            transcript.entries.len() > original,
            matches!(boundary, "sibling_feedback" | "compaction"),
            "{boundary}"
        );
        instance.stop().await.unwrap();
    }
}

#[tokio::test]
async fn foreground_bash_json_output_is_not_a_launch_receipt() {
    use crate::core::event::{ToolOutputDetails, ToolResultDetails};
    use crate::transcript::{AgentMessage, ContentBlock, TranscriptEntryKind};
    let mut transcript = Transcript::new();
    transcript.append_entry(TranscriptEntryKind::Message {
        message: AgentMessage::ToolResult {
            tool_call_id: "foreground-call".into(),
            provider_call_id: None,
            provider_item_id: None,
            tool_name: "Bash".into(),
            is_error: false,
            content: vec![ContentBlock::Text {
                metadata: None,
                text: json!({ "status": "background_started",
                "execution_id": "printed-not-launched", "completion": "resume" })
                .to_string()
                .into(),
            }],
            details: Some(ToolResultDetails {
                diff: None,
                output: Some(ToolOutputDetails {
                    total_bytes: 100,
                    total_lines: 1,
                    truncation: None,
                    full_output_path: None,
                    exit_code: 0,
                }),
                ..Default::default()
            }),
        },
    });
    let original = serde_json::to_value(&transcript).unwrap();
    let instance = AgentInstance::spawn(
        test_prepare_agent_instance_with_transcript(Some(transcript), false).await,
    );
    assert_eq!(
        serde_json::to_value(instance.transcript().await.unwrap()).unwrap(),
        original
    );
    instance.stop().await.unwrap();
}

#[tokio::test]
async fn bash_lifetime_follows_resolved_subagent_mode() {
    use crate::agent::custom::{AgentCatalog, AgentDefinition};
    use crate::agent_manager::{AgentSpawnRequest, DelegationMode};
    for mode in [DelegationMode::Foreground, DelegationMode::Background] {
        let root = std::path::PathBuf::from("/tmp")
            .join(format!("phi-child-bash-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fixture = instance_for_provider(&root, listener.local_addr().unwrap(), false).await;
        let mut phi = fixture.phi.clone();
        phi.context.agent_catalog = AgentCatalog::new(vec![
            AgentDefinition::new("shell", "run shell", "Run a command.")
                .model("child")
                .tools(["Bash"]),
        ]);
        let parent = fixture
            .manager
            .register_agent(
                phi.agent_instance_builder()
                    .working_dir(root.clone())
                    .build()
                    .await
                    .unwrap(),
            )
            .unwrap();
        let (requests, _received) = mpsc::unbounded_channel();
        let server = tokio::spawn(mock_provider(listener, requests, |request| {
            let tool_called = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "tool");
            let (delta, reason) = if request["model"] == "child" && !tool_called {
                (
                    json!({"tool_calls": [{"index": 0, "id": "background-bash", "type": "function", "function": {
                        "name": "Bash", "arguments": json!({"command": "printf ready; deadline=$((SECONDS + 5)); while ! test -f release; do (( SECONDS < deadline )) || exit 124; sleep 0.05; done", "background": true}).to_string()
                    }}]}),
                    "tool_calls",
                )
            } else {
                (json!({"content": "finished response"}), "stop")
            };
            json!({"id": "child-bash", "model": "test", "choices": [{"delta": delta, "finish_reason": reason}]})
        }));
        let creation = parent
            .spawn_subagent(AgentSpawnRequest::new("shell", "start shell").mode(mode))
            .await
            .unwrap();
        let child = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(child) = fixture.manager.get(creation.instance_id()) {
                    break child;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        let (_cancellation, cancelled) = tokio::sync::watch::channel(false);
        let completion = tokio::time::timeout(
            Duration::from_secs(5),
            child.complete_delegated_agent(cancelled),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(completion.outcome.is_ok(), "{:?}", completion.outcome);
        let execution = child.snapshot().bash_executions.first().unwrap().clone();
        assert_eq!(
            execution.status,
            if mode == DelegationMode::Foreground {
                BashStatus::Stopped
            } else {
                BashStatus::Running
            }
        );
        tokio::time::timeout(Duration::from_secs(5), child.stop_bash(&execution.id))
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), child.stop_bash(&execution.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            child.snapshot().bash_executions[0].status,
            BashStatus::Stopped
        );
        tokio::time::timeout(Duration::from_secs(5), fixture.manager.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            child.snapshot().bash_executions[0].status,
            BashStatus::Stopped
        );
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn idle_bash_delivery_follows_completion_policy() {
    use crate::transcript::{AgentMessage, ContentBlock, TranscriptEntryKind};
    use BashCompletion::{Passive, Resume};

    for (handoff, requested, exit_code) in [
        (None, Passive, 0),
        (None, Resume, 7),
        (Some(Passive), Resume, 7),
        (Some(Resume), Passive, 0),
    ] {
        let background = handoff.is_none();
        let root = std::path::PathBuf::from("/tmp")
            .join(format!("phi-bash-delivery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let instance = instance_for_provider(&root, listener.local_addr().unwrap(), false).await;
        let (requests, mut received) = mpsc::unbounded_channel();
        let server = tokio::spawn(mock_provider(listener, requests, move |request| {
            let tool_called = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "tool");
            let (delta, reason) = if !tool_called {
                (
                    json!({"tool_calls": [{"index": 0, "id": "delivery-bash", "type": "function", "function": {
                        "name": "Bash", "arguments": json!({
                            "command": format!("printf ready; deadline=$((SECONDS + 10)); while ! test -f release; do (( SECONDS < deadline )) || exit 124; sleep 0.01; done; printf done; exit {exit_code}"),
                            "background": background, "completion": requested
                        }).to_string()
                    }}]}),
                    "tool_calls",
                )
            } else {
                (json!({"content": "finished response"}), "stop")
            };
            json!({"id": "delivery-test", "model": "test", "choices": [{"delta": delta, "finish_reason": reason}]})
        }));
        instance
            .submit(TurnPrompt {
                prompt: "run an independent check".into(),
                source: UserPromptSubmitSource::Sdk,
                injected_context: Vec::new(),
                images: Vec::new(),
                tool_policy: Default::default(),
            })
            .await
            .unwrap();
        let execution = tokio::time::timeout(Duration::from_secs(5), async {
            let mut snapshots = instance.subscribe_snapshots();
            loop {
                if let Some(execution) = snapshots.snapshot().bash_executions.first() {
                    break execution.clone();
                }
                snapshots.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(execution.completion, requested);
        let completion = handoff.unwrap_or(requested);
        if let Some(selected) = handoff {
            assert_eq!(execution.mode, BashMode::Foreground);
            let handed_off = instance
                .background_bash_with_completion(&execution.id, selected)
                .await
                .unwrap();
            assert_eq!(handed_off.id, execution.id);
            assert_eq!(handed_off.completion, selected);
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let view = instance.view().await.unwrap();
                if view.snapshot.active_turn_id.is_none()
                    && serde_json::to_string(&view.transcript)
                        .unwrap()
                        .contains(if background {
                            "finished response"
                        } else {
                            "background_started"
                        })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        let before = instance.transcript().await.unwrap();
        assert_eq!(
            bash_lifecycle(&before, &execution.id),
            vec![BashStatus::Running]
        );
        let receipts = before
            .current_branch()
            .into_iter()
            .filter_map(|entry| match &entry.kind {
                TranscriptEntryKind::Message {
                    message:
                        AgentMessage::ToolResult {
                            tool_name, content, ..
                        },
                } if tool_name == "Bash" => match content.as_slice() {
                    [ContentBlock::Text { text, .. }] => {
                        serde_json::from_str::<serde_json::Value>(text).ok()
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>();
        let [receipt] = receipts.as_slice() else {
            panic!("expected one Bash receipt, got {receipts:?}");
        };
        assert_eq!(receipt["status"], "background_started");
        assert_eq!(receipt["execution_id"], execution.id);
        assert_eq!(receipt["completion"], json!(completion));
        assert!(receipt.get("background_execution_list").is_none());
        let launch_requests = std::iter::from_fn(|| received.try_recv().ok()).count();
        assert_eq!(launch_requests, if background { 2 } else { 1 });
        std::fs::write(root.join("release"), "").unwrap();
        let view = tokio::time::timeout(Duration::from_secs(5), instance.wait_for_quiescence(None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            view.snapshot.bash_executions[0].status,
            if exit_code == 0 {
                BashStatus::Completed
            } else {
                BashStatus::Failed
            }
        );
        let requests = std::iter::from_fn(|| received.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(requests.len(), usize::from(completion == Resume));
        if let Some(request) = requests.first() {
            assert!(request.to_string().contains("readydone"));
        }
        let history = serde_json::to_string(&view.transcript).unwrap();
        assert!(history.contains("readydone"));
        assert!(history.contains(r#"\"background_execution_list\":[]"#));
        assert!(history.contains("not human input or approval"));
        assert_eq!(
            instance.read_bash_output(&execution.id).await.unwrap(),
            "readydone"
        );
        assert_eq!(history.matches("phi_sdk.bash_feedback").count(), 1);
        assert_eq!(
            bash_lifecycle(&view.transcript, &execution.id),
            vec![BashStatus::Running, view.snapshot.bash_executions[0].status]
        );
        instance
            .submit(TurnPrompt {
                prompt: "what was the result?".into(),
                source: UserPromptSubmitSource::Sdk,
                injected_context: Vec::new(),
                images: Vec::new(),
                tool_policy: Default::default(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), instance.wait_for_quiescence(None))
            .await
            .unwrap()
            .unwrap();
        assert!(
            received
                .recv()
                .await
                .unwrap()
                .to_string()
                .contains("readydone")
        );
        instance.stop().await.unwrap();
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn bash_results_join_active_turn_at_request_boundary() {
    for completion in ["passive", "resume"] {
        let root = std::path::PathBuf::from("/tmp")
            .join(format!("phi-bash-boundary-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let instance = instance_for_provider(&root, listener.local_addr().unwrap(), false).await;
        let (requests, mut received) = mpsc::unbounded_channel();
        let server = tokio::spawn(mock_provider(listener, requests, move |request| {
            let messages = request["messages"].to_string();
            let (delta, reason) = if !messages.contains("background_started") {
                let calls = [0, 7, 0].into_iter().enumerate().map(|(index, exit_code)| {
                    let (gate, policy) = if index == 2 {
                        ("release_remaining", "passive")
                    } else {
                        ("release_background", completion)
                    };
                    json!({"index": index, "id": format!("background-{index}"), "type": "function", "function": {
                        "name": "Bash", "arguments": json!({
                            "command": format!("deadline=$((SECONDS + 10)); while ! test -f {gate}; do (( SECONDS < deadline )) || exit 124; sleep 0.01; done; printf result-{index}; exit {exit_code}"),
                            "background": true, "completion": policy
                        }).to_string()
                    }})
                }).collect::<Vec<_>>();
                (json!({"tool_calls": calls}), "tool_calls")
            } else if !messages.contains("foreground-wait") {
                (
                    json!({"tool_calls": [{"index": 0, "id": "foreground-wait", "type": "function", "function": {
                        "name": "Bash", "arguments": json!({
                            "command": "deadline=$((SECONDS + 10)); while ! test -f release_foreground; do (( SECONDS < deadline )) || exit 124; sleep 0.01; done; printf foreground-done",
                            "background": false, "completion": completion
                        }).to_string()
                    }}]}),
                    "tool_calls",
                )
            } else {
                (json!({"content": "all results handled"}), "stop")
            };
            json!({"id": "boundary-test", "model": "test", "choices": [{"delta": delta, "finish_reason": reason}]})
        }));
        instance
            .submit(TurnPrompt {
                prompt: "run parallel checks and summarize".into(),
                source: UserPromptSubmitSource::Sdk,
                injected_context: Vec::new(),
                images: Vec::new(),
                tool_policy: Default::default(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut snapshots = instance.subscribe_snapshots();
            loop {
                if snapshots
                    .snapshot()
                    .bash_executions
                    .iter()
                    .any(|execution| {
                        execution.mode == BashMode::Foreground
                            && execution.status == BashStatus::Running
                    })
                {
                    break;
                }
                snapshots.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        std::fs::write(root.join("release_background"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut snapshots = instance.subscribe_snapshots();
            loop {
                if snapshots
                    .snapshot()
                    .bash_executions
                    .iter()
                    .filter(|execution| {
                        execution.mode == BashMode::Background
                            && execution.status != BashStatus::Running
                    })
                    .count()
                    == 2
                {
                    break;
                }
                snapshots.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let before = instance.transcript().await.unwrap();
        assert!(
            !serde_json::to_string(&before)
                .unwrap()
                .contains("Bash execution outcome.")
        );
        let view = instance.view().await.unwrap();
        let remaining = view
            .snapshot
            .bash_executions
            .iter()
            .find(|execution| execution.tool_call_id == "background-2")
            .unwrap();
        assert_eq!(remaining.status, BashStatus::Running);
        std::fs::write(root.join("release_foreground"), "").unwrap();
        let final_request = tokio::time::timeout(Duration::from_secs(5), async {
            received.recv().await.unwrap();
            received.recv().await.unwrap();
            received.recv().await.unwrap()
        })
        .await
        .unwrap()
        .to_string();
        assert!(final_request.contains("result-0"));
        assert!(final_request.contains("result-1"));
        assert!(final_request.contains("Bash execution outcome."));
        let list = format!(r#"\"background_execution_list\":[\"{}\"]"#, remaining.id);
        assert_eq!(final_request.matches(&list).count(), 2);

        std::fs::write(root.join("release_remaining"), "").unwrap();
        let view = tokio::time::timeout(Duration::from_secs(5), instance.wait_for_quiescence(None))
            .await
            .unwrap()
            .unwrap();
        assert!(received.try_recv().is_err(), "{completion}: extra request");
        let history = serde_json::to_string(&view.transcript).unwrap();
        assert_eq!(history.matches("phi_sdk.bash_feedback").count(), 3);
        assert_eq!(history.matches("Bash execution outcome.").count(), 3);
        instance.stop().await.unwrap();
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn bash_cancellation_is_passive() {
    for termination in ["user_cancelled", "unexpected_exit", "agent_stopped"] {
        let root = std::path::PathBuf::from("/tmp")
            .join(format!("phi-bash-recovery-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let instance = instance_for_provider(&root, listener.local_addr().unwrap(), false).await;
        let (requests, mut received) = mpsc::unbounded_channel();
        let server = tokio::spawn(mock_provider(listener, requests, |request| {
            let tool_called = request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "tool");
            let (delta, reason) = if !tool_called {
                (
                    json!({"tool_calls": [{"index": 0, "id": "recoverable-bash", "type": "function", "function": {
                        "name": "Bash", "arguments": json!({"command": "printf ready; deadline=$((SECONDS + 5)); while ! test -f release; do (( SECONDS < deadline )) || exit 124; sleep 0.05; done; kill -TERM $$", "background": true}).to_string()
                    }}]}),
                    "tool_calls",
                )
            } else {
                (json!({"content": "notification handled"}), "stop")
            };
            json!({"id": "bash-recovery", "model": "test", "choices": [{"delta": delta, "finish_reason": reason}]})
        }));
        instance
            .submit(TurnPrompt {
                tool_policy: Default::default(),
                prompt: "run the command".into(),
                source: UserPromptSubmitSource::Sdk,
                injected_context: Vec::new(),
                images: Vec::new(),
            })
            .await
            .unwrap();
        let execution = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(execution) = instance.snapshot().bash_executions.first().cloned()
                    && instance.read_bash_output(&execution.id).await.unwrap() == "ready"
                {
                    break execution;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        if termination == "user_cancelled" {
            tokio::time::timeout(Duration::from_secs(5), instance.stop_bash(&execution.id))
                .await
                .unwrap()
                .unwrap();
        } else if termination == "unexpected_exit" {
            std::fs::write(root.join("release"), "").unwrap();
        }
        let view = if termination == "agent_stopped" {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !serde_json::to_string(&instance.transcript().await.unwrap())
                    .unwrap()
                    .contains("notification handled")
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            instance.stop().await.unwrap();
            instance.view().await.unwrap()
        } else {
            tokio::time::timeout(Duration::from_secs(5), instance.wait_for_quiescence(None))
                .await
                .unwrap()
                .unwrap()
        };
        let history = serde_json::to_string(&view.transcript).unwrap();
        let requests = std::iter::from_fn(|| received.try_recv().ok()).collect::<Vec<_>>();
        let request_count = requests.len();
        if termination == "agent_stopped" {
            assert_eq!(request_count, 2);
            assert_eq!(
                bash_lifecycle(&view.transcript, &execution.id),
                vec![BashStatus::Running, BashStatus::Stopped]
            );
            let restored = AgentInstance::spawn(
                test_prepare_agent_instance_with_transcript(Some(view.transcript.clone()), false)
                    .await,
            );
            let restored_view = restored.wait_for_quiescence(None).await.unwrap();
            assert_eq!(restored_view.snapshot.status, AgentInstanceStatus::Idle);
            assert!(restored_view.snapshot.bash_executions.is_empty());
            let recovered = serde_json::to_string(&restored_view.transcript).unwrap();
            assert!(recovered.contains("previous Agent runtime"));
            assert!(recovered.contains("Its terminal state was recorded"));
            assert!(!recovered.contains("terminal outcome is unknown"));
            restored.stop().await.unwrap();
        } else if termination == "user_cancelled" {
            assert_eq!(view.snapshot.bash_executions[0].status, BashStatus::Stopped);
            assert!(history.contains("user_cancelled"));
            assert!(history.contains("not human input or approval"));
            assert_eq!(
                request_count, 2,
                "user cancellation must not wake the model"
            );
            instance
                .submit(TurnPrompt {
                    prompt: "continue with other work".into(),
                    source: UserPromptSubmitSource::Sdk,
                    injected_context: Vec::new(),
                    images: Vec::new(),
                    tool_policy: Default::default(),
                })
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), instance.wait_for_quiescence(None))
                .await
                .unwrap()
                .unwrap();
            let request = received.try_recv().unwrap().to_string();
            assert!(request.contains("user_cancelled"));
            assert!(received.try_recv().is_err());
            assert_eq!(instance.snapshot().bash_executions.len(), 1);
        } else {
            assert_eq!(view.snapshot.bash_executions[0].status, BashStatus::Failed);
            assert!((2..=3).contains(&request_count));
            assert!(
                requests
                    .iter()
                    .any(|request| request.to_string().contains("Bash execution outcome.")),
                "unexpected failure must reach the active or resumed turn"
            );
        }
        tokio::time::timeout(Duration::from_secs(5), instance.manager.shutdown())
            .await
            .unwrap()
            .unwrap();
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }
}

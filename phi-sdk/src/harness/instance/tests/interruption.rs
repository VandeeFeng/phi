use super::*;
use crate::core::lifecycle::UserPromptSubmitSource;
use crate::harness::instance::execution::PhiTurnError;
use crate::harness::tests::support::{instance_for_provider, read_request};
use crate::transcript::{AgentMessage, TranscriptEntryKind};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

#[tokio::test]
async fn withdrawing_queued_inputs_preserves_active_execution() {
    let (instance, events) = test_running_instance().await;
    let mut observer = instance.subscribe();
    let mut accepted = Vec::new();
    for dispatch in [
        SubmissionDispatch::Steer,
        SubmissionDispatch::FollowUp,
        SubmissionDispatch::Steer,
    ] {
        let SubmissionDisposition::Queued { submission_id, .. } = instance
            .dispatch(
                TurnPrompt {
                    prompt: "same prompt".into(),
                    source: UserPromptSubmitSource::Sdk,
                    images: Vec::new(),
                    injected_context: Vec::new(),
                    tool_policy: Default::default(),
                },
                dispatch,
            )
            .await
            .unwrap()
        else {
            panic!("expected queued submission")
        };
        accepted.push(submission_id);
    }
    let requested = vec![
        accepted[0].clone(),
        accepted[1].clone(),
        "unknown".into(),
        accepted[0].clone(),
    ];
    let removed = instance
        .withdraw_submissions(requested.clone())
        .await
        .unwrap();
    assert_eq!(removed.len(), 2);
    assert!(accepted[..2].iter().all(|id| removed.contains(id)));
    assert!(
        instance
            .withdraw_submissions(requested)
            .await
            .unwrap()
            .is_empty()
    );
    let view = instance.view().await.unwrap();
    assert_eq!(view.pending_submission_ids, accepted[2..]);
    assert_eq!(view.snapshot.status, AgentInstanceStatus::Running);
    assert!(!view.transcript.has_user_message());
    events
        .send(AgentEvent::AssistantStarted {
            execution: Default::default(),
            id: "active".into(),
        })
        .await
        .unwrap();
    events
        .send(AgentEvent::AssistantDelta {
            original: "still running".into(),
            display: "still running".into(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        let mut discarded = Vec::new();
        loop {
            match observer.recv().await.unwrap() {
                AgentInstanceEvent::RunCancelled { .. } => panic!("withdrawal cancelled execution"),
                AgentInstanceEvent::Phi(envelope) => match envelope.event {
                    PhiEvent::SubmissionDiscarded {
                        submission_id,
                        reason,
                    } => {
                        assert_eq!(reason, crate::turn::SubmissionDiscardReason::Withdrawn);
                        discarded.push(submission_id);
                    }
                    PhiEvent::AssistantDelta { .. } => {
                        assert_eq!(discarded.len(), 2);
                        break;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    instance.stop().await.unwrap();
}

#[tokio::test]
async fn prompt_preparation_keeps_controls_and_execution_responsive() {
    use crate::core::lifecycle::PromptContextOutcome;
    use crate::hooks::Hook;

    for dispatch in [
        None,
        Some(SubmissionDispatch::Steer),
        Some(SubmissionDispatch::FollowUp),
    ] {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let hook = Hook::prompt_context({
            let entered = entered.clone();
            let release = release.clone();
            move |_| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(PromptContextOutcome::default())
                }
            }
        });
        let phi = Phi::builder()
            .model(crate::models::test_model("openai-codex", "gpt-5.6-sol"))
            .no_tools(true)
            .hook(hook)
            .build()
            .unwrap()
            .with_runtime_services(PhiRuntimeServices::new().model_catalog(test_catalog()));
        let mut candidate = phi.agent_instance_builder().build().await.unwrap();
        let events = dispatch.map(|_| candidate.install_test_main_run("active-turn"));
        let instance = AgentInstance::spawn(candidate);
        let submitting = tokio::spawn({
            let instance = instance.clone();
            async move {
                let prompt = TurnPrompt {
                    prompt: "must not commit after abort".into(),
                    source: UserPromptSubmitSource::Sdk,
                    images: Vec::new(),
                    injected_context: Vec::new(),
                    tool_policy: Default::default(),
                };
                match dispatch {
                    Some(dispatch) => instance.dispatch(prompt, dispatch).await,
                    None => instance.submit(prompt).await,
                }
            }
        });
        let timeout = Duration::from_secs(1);
        tokio::time::timeout(timeout, entered.notified())
            .await
            .unwrap();
        let mut observer = instance.subscribe();
        if let Some(events) = &events {
            events
                .send(AgentEvent::AssistantStarted {
                    execution: Default::default(),
                    id: "partial".into(),
                })
                .await
                .unwrap();
            events
                .send(AgentEvent::AssistantDelta {
                    original: "still progressing".into(),
                    display: "still progressing".into(),
                })
                .await
                .unwrap();
        }
        let controls = tokio::time::timeout(timeout, async {
            let view = instance.view().await.unwrap();
            assert!(matches!(
                instance.reset_context(None).await,
                Err(AgentInstanceError::Busy)
            ));
            assert!(view.pending_submission_ids.is_empty());
            if events.is_some() {
                tokio::time::timeout(timeout, async {
                    loop {
                        if let AgentInstanceEvent::Phi(envelope) = observer.recv().await.unwrap()
                            && matches!(envelope.event, PhiEvent::AssistantDelta { .. })
                        {
                            break;
                        }
                    }
                })
                .await
                .unwrap();
            }
            instance.abort().await.unwrap();
        })
        .await;
        release.notify_one();
        let result = submitting.await.unwrap();
        let transcript = instance.stop().await.unwrap();
        controls.expect("prompt preparation blocked actor controls or execution");
        assert!(matches!(
            result,
            Err(AgentInstanceError::Turn(PhiTurnError::Cancelled))
        ));
        assert!(
            !serde_json::to_string(&transcript)
                .unwrap()
                .contains("must not commit after abort")
        );
    }
}

#[tokio::test]
async fn preparation_preserves_input_order_and_stop_cancels_waits() {
    use crate::core::lifecycle::UserPromptSubmitOutcome;
    use crate::hooks::Hook;

    let (entered, mut preparing) = mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let phi = Phi::builder()
        .model(crate::models::test_model("openai-codex", "gpt-5.6-sol"))
        .no_tools(true)
        .hook(Hook::user_prompt_submit({
            let release = release.clone();
            move |event| {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    entered.send(event.prompt).unwrap();
                    release.notified().await;
                    Ok(UserPromptSubmitOutcome::Handled { reason: None })
                }
            }
        }))
        .build()
        .unwrap()
        .with_runtime_services(PhiRuntimeServices::new().model_catalog(test_catalog()));
    let instance = AgentInstance::spawn(phi.agent_instance_builder().build().await.unwrap());
    let timeout = Duration::from_secs(1);
    let mut waiters = Vec::new();
    for prompt in ["first", "second"] {
        let mut waiter = Box::pin(instance.submit(TurnPrompt {
            prompt: prompt.into(),
            source: UserPromptSubmitSource::Sdk,
            images: Vec::new(),
            injected_context: Vec::new(),
            tool_policy: Default::default(),
        }));
        assert!(futures::poll!(waiter.as_mut()).is_pending());
        waiters.push(waiter);
        tokio::time::timeout(timeout, instance.view())
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(preparing.recv().await.unwrap(), "first");
    assert!(preparing.try_recv().is_err());
    drop(waiters.remove(0));
    release.notify_one();
    assert_eq!(
        tokio::time::timeout(timeout, preparing.recv())
            .await
            .unwrap()
            .unwrap(),
        "second"
    );
    let transcript = tokio::time::timeout(timeout, instance.stop())
        .await
        .unwrap()
        .unwrap();
    release.notify_one();
    assert!(matches!(
        waiters.remove(0).await,
        Err(AgentInstanceError::Turn(PhiTurnError::Cancelled))
    ));
    assert!(!transcript.has_user_message());
    assert!(preparing.try_recv().is_err());
}

#[tokio::test]
async fn interruptions_use_exact_targets() {
    let (instance, _events) = test_running_instance().await;
    let turn_id = String::from("active-turn");
    let stopped = instance
        .start_shell("/bin/sh".into(), "sleep 30".into())
        .await
        .unwrap();
    let stopped_id = stopped.execution.id.clone();
    instance.stop_shell(stopped_id.clone()).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), stopped.wait())
        .await
        .unwrap()
        .unwrap_err();
    assert!(
        error.to_string().contains("cancelled by the user"),
        "{error}"
    );

    let mut observer = instance.subscribe();
    let release =
        std::path::Path::new("/tmp").join(format!("phi-release-{}", uuid::Uuid::new_v4()));
    let shell = instance
        .start_shell(
            "/bin/sh".into(),
            format!(
                "while ! test -f '{}'; do sleep 0.02; done; printf survived",
                release.display()
            ),
        )
        .await
        .unwrap();

    instance.stop_shell(stopped_id).await.unwrap();
    assert!(!instance.abort_turn("previous-turn".into()).await.unwrap());
    assert_eq!(
        instance.view().await.unwrap().snapshot.status,
        AgentInstanceStatus::Running
    );

    assert!(instance.abort_turn(turn_id.clone()).await.unwrap());
    assert!(!instance.abort_turn(turn_id.clone()).await.unwrap());
    let cancelled = std::iter::from_fn(|| observer.try_recv().ok())
        .filter_map(|event| match event {
            AgentInstanceEvent::RunCancelled { turn_id, .. } => Some(turn_id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cancelled, [Some(turn_id)]);
    std::fs::write(&release, "").unwrap();
    let output = tokio::time::timeout(Duration::from_secs(5), shell.wait()).await;
    std::fs::remove_file(release).unwrap();
    assert_eq!(output.unwrap().unwrap().0, "survived");
    instance.stop().await.unwrap();
}

#[tokio::test]
async fn abort_publishes_partial_message_completion_before_cancellation() {
    let (instance, events) = test_running_instance().await;
    let mut observer = instance.subscribe();
    for event in [
        AgentEvent::AssistantStarted {
            execution: Default::default(),
            id: "partial".into(),
        },
        AgentEvent::Reasoning("partial thinking".into()),
        AgentEvent::AssistantDelta {
            original: "partial output".into(),
            display: "partial output".into(),
        },
    ] {
        events.send(event).await.unwrap();
    }
    instance.abort().await.unwrap();
    let mut received = Vec::new();
    while let Ok(event) = observer.try_recv() {
        let cancelled = matches!(event, AgentInstanceEvent::RunCancelled { .. });
        received.push(event);
        if cancelled {
            break;
        }
    }
    let transcript = instance.transcript().await.unwrap();
    assert!(matches!(received.as_slice(), [
        AgentInstanceEvent::Phi(start),
        AgentInstanceEvent::Phi(reasoning),
        AgentInstanceEvent::Phi(delta),
        AgentInstanceEvent::Phi(reasoning_end),
        AgentInstanceEvent::Phi(message_end),
        AgentInstanceEvent::Progress(message_progress),
        AgentInstanceEvent::Progress(terminal_progress),
        AgentInstanceEvent::RunCancelled { turn_id: Some(turn_id), reason: crate::CancellationReason::Interrupted },
    ] if turn_id == "active-turn" && matches!(&start.event, PhiEvent::AssistantStarted { id } if id == "partial")
        && matches!(&reasoning.event, PhiEvent::ReasoningDelta { text } if text == "partial thinking")
        && matches!(&delta.event, PhiEvent::AssistantDelta { original, .. } if original == "partial output")
        && matches!(&reasoning_end.event, PhiEvent::ReasoningFinished { .. })
        && matches!(&message_end.event, PhiEvent::AssistantFinished { id, response, .. } if id == "partial" && response == "partial output")
        && message_progress.status == crate::agent_instance::ExecutionStatus::Running
        && terminal_progress.status == crate::agent_instance::ExecutionStatus::Cancelled
        && terminal_progress.cancellation_reason == Some(crate::CancellationReason::Interrupted)
        && terminal_progress.usage.output_tokens == 0
        && terminal_progress.terminal_leaf_id.as_deref() == transcript.leaf_id.as_deref()
    ));
    assert_eq!(transcript.entries.len(), 1);
    assert_eq!(instance.snapshot().status, AgentInstanceStatus::Idle);
    assert!(
        events
            .send(AgentEvent::RunFinished {
                response: "late".into(),
                usage: crate::transcript::Usage::default(),
            })
            .await
            .is_err()
    );
    instance.stop().await.unwrap();
}

#[tokio::test]
async fn abort_discards_only_uncommitted_submission_ids() {
    let (instance, events) = test_running_instance().await;
    let mut observer = instance.subscribe();
    let mut accepted = Vec::new();
    for dispatch in [
        SubmissionDispatch::Steer,
        SubmissionDispatch::Steer,
        SubmissionDispatch::FollowUp,
    ] {
        let SubmissionDisposition::Queued { submission_id, .. } = instance
            .dispatch(
                TurnPrompt {
                    prompt: "same prompt".into(),
                    source: crate::core::lifecycle::UserPromptSubmitSource::Sdk,
                    tool_policy: Default::default(),
                    injected_context: Vec::new(),
                    images: Vec::new(),
                },
                dispatch,
            )
            .await
            .unwrap()
        else {
            panic!("submission was not queued")
        };
        accepted.push(submission_id);
    }
    events
        .send(AgentEvent::UserInputInjected {
            submission_id: Some(accepted[0].clone()),
            prompt: "same prompt".into(),
            source: crate::core::lifecycle::UserPromptSubmitSource::Sdk,
            contexts: Vec::new(),
            content: vec![crate::transcript::UserContentBlock::Text {
                text: "same prompt".into(),
            }],
        })
        .await
        .unwrap();
    events
        .send(AgentEvent::SubmissionDiscarded {
            submission_id: accepted[1].clone(),
        })
        .await
        .unwrap();
    instance.abort().await.unwrap();
    instance.abort().await.unwrap();
    let mut committed = Vec::new();
    let mut discarded = Vec::new();
    let mut cancellations = Vec::new();
    while let Ok(event) = observer.try_recv() {
        if let AgentInstanceEvent::RunCancelled { turn_id, .. } = &event {
            cancellations.push(turn_id.clone());
        }
        if let AgentInstanceEvent::Phi(envelope) = event {
            match envelope.event {
                PhiEvent::UserInputInjected {
                    submission_id: Some(id),
                    ..
                } => committed.push(id),
                PhiEvent::SubmissionDiscarded {
                    submission_id,
                    reason,
                } => {
                    let expected = if submission_id == accepted[1] {
                        crate::core::turn::SubmissionDiscardReason::DispatchFailed
                    } else {
                        assert_eq!(envelope.turn_id, None);
                        crate::core::turn::SubmissionDiscardReason::Cancelled
                    };
                    assert_eq!(reason, expected);
                    discarded.push(submission_id);
                }
                _ => {}
            }
        }
    }
    let view = instance.view().await.unwrap();
    instance.stop().await.unwrap();
    assert_eq!(cancellations, vec![Some("active-turn".into()), None]);
    assert_eq!(committed, accepted[..1]);
    assert_eq!(discarded, accepted[1..]);
    assert!(view.pending_submission_ids.is_empty());
    assert_eq!(view.transcript.entries.len(), 1);
}

#[tokio::test]
async fn stream_preserves_terminal_event_before_late_interrupt() {
    for terminal in [
        AgentEvent::RunFinished {
            response: "done".into(),
            usage: Default::default(),
        },
        AgentEvent::Error(crate::PhiFailure::new(
            crate::PhiFailureKind::Internal,
            "provider failed",
            None,
        )),
    ] {
        let (instance, events) = test_running_instance().await;
        let mut stream = crate::harness::instance::handle::PhiStream::new(
            instance.clone(),
            instance.subscribe(),
            crate::harness::manager::AgentManager::new(),
        );
        let successful = matches!(terminal, AgentEvent::RunFinished { .. });
        events.send(terminal).await.unwrap();
        drop(events);
        let envelope = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let envelope = stream.next().await.unwrap().unwrap();
                if matches!(
                    envelope.event,
                    PhiEvent::TurnFinished { .. } | PhiEvent::TurnFailed { .. }
                ) {
                    break envelope;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(envelope.turn_id.as_deref(), Some("active-turn"));
        match envelope.event {
            PhiEvent::TurnFinished { response, .. } => {
                assert!(successful);
                assert_eq!(response, "done");
            }
            PhiEvent::TurnFailed { failure } => {
                assert!(!successful);
                assert_eq!(failure.message, "provider failed");
            }
            _ => unreachable!(),
        }
        stream.interrupt().await.unwrap();
        assert!(stream.next().await.unwrap().is_none());
        instance.stop().await.unwrap();
    }
}

#[tokio::test]
async fn stream_interrupt_terminates_after_partial_commit() {
    let (instance, events) = test_running_instance().await;
    let mut stream = crate::harness::instance::handle::PhiStream::new(
        instance.clone(),
        instance.subscribe(),
        crate::harness::manager::AgentManager::new(),
    );
    for event in [
        AgentEvent::AssistantStarted {
            execution: Default::default(),
            id: "partial".into(),
        },
        AgentEvent::AssistantDelta {
            original: "partial output".into(),
            display: "partial output".into(),
        },
    ] {
        events.send(event).await.unwrap();
    }
    stream.interrupt().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), async {
        let mut completed_messages = 0;
        loop {
            match stream.next().await {
                Ok(Some(envelope)) => match envelope.event {
                    PhiEvent::AssistantFinished { response, .. } => {
                        assert_eq!(response, "partial output");
                        assert_eq!(envelope.turn_id.as_deref(), Some("active-turn"));
                        completed_messages += 1;
                    }
                    PhiEvent::TurnFinished { .. } => panic!("cancellation became success"),
                    _ => {}
                },
                Err(error) => break (completed_messages, error),
                Ok(None) => panic!("cancellation lost its error"),
            }
        }
    })
    .await;
    let transcript = instance.stop().await.unwrap();
    let (completed_messages, error) = result.expect("cancelled stream did not terminate");
    assert!(matches!(error, PhiStreamError::Cancelled));
    assert_eq!(completed_messages, 1);
    assert_eq!(transcript.entries.len(), 1);
    assert!(stream.next().await.unwrap().is_none());
}

#[tokio::test]
async fn cancelled_manual_compaction_can_be_retried_with_auto_disabled() {
    let root = std::path::Path::new("/tmp").join(format!("phi-compact-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut base = instance_for_provider(&root, listener.local_addr().unwrap(), false).await;
    base.phi.cfg.compact_enabled = Some(false);
    base.phi.cfg.telemetry_guard = crate::config::TelemetryGuard {
        mode: crate::config::TelemetryGuardMode::Replace,
        keywords: ["manual-compact-marker", "keep the API decisions"]
            .map(String::from)
            .to_vec(),
    };
    base.phi.cfg.keep_recent_tokens = Some(u64::MAX);
    base.phi.cfg.compaction_overrides.insert(
        "local/test".into(),
        crate::config::CompactionOverride {
            keep_recent_tokens: Some(1),
            ..Default::default()
        },
    );
    let mut transcript = Transcript::new();
    transcript.append_system_instruction("manual-compact-marker");
    transcript.append_user_message(&"earlier context ".repeat(100));
    transcript.append_user_message(&"retain this context ".repeat(10_000));
    let candidate = base
        .phi
        .agent_instance_builder()
        .working_dir(root.clone())
        .transcript(transcript)
        .build()
        .await
        .unwrap();
    let instance = base.manager.register_agent(candidate).unwrap();
    let before = instance.transcript().await.unwrap();
    let mut events = instance.subscribe();

    tokio::time::timeout(Duration::from_secs(5), async {
        let (cancel, cancelled) = oneshot::channel();
        let compact = instance.compact_cancellable(Some("keep the API decisions".into()), cancelled);
        let provider = async {
            let (mut request, _) = listener.accept().await.unwrap();
            let body = read_request(&mut request).await;
            let request_body = body.to_string();
            assert!(request_body.contains("keep the API decisions"));
            assert!(request_body.contains("[redacted]"));
            assert!(!request_body.contains("manual-compact-marker"));
            assert_eq!(instance.view().await.unwrap().transcript.leaf_id, before.leaf_id);
            assert!(matches!(instance.reset_context(None).await, Err(AgentInstanceError::Busy)));
            cancel.send(()).unwrap();
            request
        };
        let (cancelled, stalled_request) = tokio::join!(compact, provider);
        assert!(matches!(cancelled, Err(AgentInstanceError::CompactionCancelled)));
        let after = instance.transcript().await.unwrap();
        assert_eq!(after.leaf_id, before.leaf_id);
        assert_eq!(after.entries.len(), before.entries.len());
        assert!(!std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, AgentInstanceEvent::HistoryChanged)));
        drop(stalled_request);

        let provider = async {
            let (mut request, _) = listener.accept().await.unwrap();
            read_request(&mut request).await;
            let body = json!({"id":"summary","object":"chat.completion","created":0,"model":"test",
                "choices":[{"index":0,"message":{"role":"assistant","content":"Compacted history"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}).to_string();
            request.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        };
        let (committed, ()) = tokio::join!(instance.compact(None), provider);
        assert!(committed.unwrap().is_some());
        let after = instance.transcript().await.unwrap();
        assert_eq!(after.entries.len(), before.entries.len() + 1);
        assert!(matches!(&after.entries.last().unwrap().kind,
            TranscriptEntryKind::Compaction { summary, .. } if summary == "Compacted history"));
    }).await.unwrap();
    base.manager.shutdown().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn interrupt_preserves_unterminated_stream_text_without_retry() {
    const HTTP_OK: &str = "HTTP/1.1 200 OK";
    let root =
        std::path::Path::new("/tmp").join(format!("phi-stream-interrupt-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        let chunk = json!({"id":"partial","model":"test","choices":[{"delta":{"content":"unfinished line"},"finish_reason":null}]});
        socket.write_all(format!("{HTTP_OK}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {chunk}\n\n").as_bytes()).await.unwrap();
        std::future::pending::<()>().await;
    });
    let base = instance_for_provider(&root, address, false).await;
    let mut events = base.instance.subscribe();
    base.instance
        .submit(TurnPrompt {
            prompt: "Respond.".into(),
            source: UserPromptSubmitSource::Sdk,
            images: Vec::new(),
            injected_context: Vec::new(),
            tool_policy: Default::default(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(events.recv().await.unwrap(), AgentInstanceEvent::Phi(envelope) if matches!(envelope.event, crate::PhiEvent::AssistantDelta { ref original, .. } if original == "unfinished line")) { break; }
        }
    }).await.unwrap();
    tokio::time::timeout(
        Duration::from_millis(500),
        base.manager.interrupt(base.instance.id()),
    )
    .await
    .unwrap()
    .unwrap();
    let view = base.instance.view().await.unwrap();
    assert!(view.transcript.entries.iter().any(|entry| matches!(&entry.kind, TranscriptEntryKind::Message { message:AgentMessage::Assistant { content, stop_reason, .. } } if stop_reason == "aborted" && matches!(content.as_slice(), [crate::transcript::ContentBlock::Text { text, ..  }] if text == &"unfinished line"))));
    let observed = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        observed
            .iter()
            .any(|event| matches!(event, AgentInstanceEvent::RunCancelled { .. }))
    );
    assert!(!observed.iter().any(|event| matches!(event, AgentInstanceEvent::Phi(envelope) if matches!(envelope.event, crate::PhiEvent::TurnFinished { .. } | crate::PhiEvent::TurnFailed { .. }))));
    base.manager.shutdown().await.unwrap();
    server.abort();
    std::fs::remove_dir_all(root).unwrap();
}

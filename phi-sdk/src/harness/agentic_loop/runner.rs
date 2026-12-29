use super::response::{
    AccountedUsage, assistant_image_source, collect_tool_calls, fail_tool_calls,
    flush_display_delta, tool_call_event, transcript_content, transcript_usage,
};
use super::tools::ToolBatchItem;
use super::{AgentRuntime, AgenticLoop};
use crate::context::CompactionTrigger;
use crate::core::event::{
    AgentEvent, PhiFailure, PhiFailureKind, ProviderRecovery, RecoveryReason,
};
use crate::core::lifecycle::{AgentRunEvent, AgentTurnEvent, ToolBatchEvent};
use crate::core::turn::{PreparedTurnPrompt, QueuedSubmissionDrainMode};
use crate::hooks::{
    HookRegistry, emit_after_provider_response, emit_agent_end, emit_agent_start,
    emit_agent_turn_start, emit_before_provider_request, emit_context, emit_post_tool_batch,
    emit_stop_failure, notify_completion,
};
use crate::provider::generation::{
    self, GenerationFinish, GenerationModel, PreparedGeneration, RequestMessage,
};
use crate::transcript::{Transcript, Usage};
use compact_str::CompactString;
#[cfg(test)]
use rig::completion::Message;
use rig::completion::{AssistantContent, CompletionRequest};
use rig::error::ProviderError;
use rig::streaming::{Item, StreamEvent};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, thiserror::Error)]
enum LoopError {
    #[error("{source}")]
    Provider {
        source: ProviderError,
        retries: usize,
        retry_cancelled: bool,
        retry_delay_exceeded: Option<(Duration, Duration)>,
    },
    #[error(transparent)]
    Local(#[from] PhiFailure),
    #[error("maximum turns exceeded ({0})")]
    MaxTurns(usize),
}

impl From<ProviderError> for LoopError {
    fn from(source: ProviderError) -> Self {
        Self::Provider {
            source,
            retries: 0,
            retry_cancelled: false,
            retry_delay_exceeded: None,
        }
    }
}

pub(crate) struct RequestContext {
    pub(crate) messages: Vec<RequestMessage>,
    pub(crate) loaded_tools: std::collections::BTreeMap<String, Option<String>>,
    pub(crate) budget: Option<crate::context::RequestBudget>,
    pub(crate) compaction: Option<crate::context::PreparedCompaction>,
}

pub(crate) enum CompletionDecision {
    Finish,
    Continue(PreparedTurnPrompt),
    Stop,
}

pub(crate) enum CompletionBudget {
    Remaining,
    Exhausted,
}

pub(crate) enum RoundRequest {
    LoadTools(
        std::collections::BTreeMap<String, Option<String>>,
        oneshot::Sender<()>,
    ),
    CodemodeStore(oneshot::Sender<std::collections::BTreeMap<String, serde_json::Value>>),
    CommitCodemodeStore(phi_codemode::StoreWrites, oneshot::Sender<()>),
    Context(
        CompactionTrigger,
        crate::context::HistoryTarget,
        oneshot::Sender<Result<RequestContext, PhiFailure>>,
    ),
    EndTurn(crate::core::lifecycle::AgentTurnEvent, oneshot::Sender<()>),
    Complete(
        String,
        CompletionBudget,
        oneshot::Sender<Result<CompletionDecision, PhiFailure>>,
    ),
    CommitInput(PreparedTurnPrompt, AgentInputCommit, oneshot::Sender<bool>),
    RecoverProvider {
        recovery: ProviderRecovery,
        failed_assistant: Option<String>,
        delay: std::time::Duration,
        reply: oneshot::Sender<Result<RecoveryDecision, PhiFailure>>,
    },
}

pub(crate) enum RecoveryDecision {
    Disabled,
    Compact(Option<CompactString>),
    Retry(RetryBackoff),
}

pub(crate) struct RetryBackoff {
    pub(crate) deadline: tokio::time::Instant,
    cancelled: oneshot::Receiver<()>,
}

impl RetryBackoff {
    pub(crate) fn start(delay: std::time::Duration) -> (Self, oneshot::Sender<()>) {
        let (cancel, cancelled) = oneshot::channel();
        (
            Self {
                deadline: tokio::time::Instant::now() + delay,
                cancelled,
            },
            cancel,
        )
    }
}

enum FailedAttempt {
    Provider {
        error: ProviderError,
        assistant_id: Option<String>,
    },
    ContextLength(String),
}

#[derive(Clone)]
pub(crate) struct RoundControl(mpsc::Sender<RoundRequest>);

impl RoundControl {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<RoundRequest>) {
        let (sender, receiver) = mpsc::channel(1);
        (Self(sender), receiver)
    }

    pub(super) async fn load_tools(
        &self,
        tools: std::collections::BTreeMap<String, Option<String>>,
    ) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(RoundRequest::LoadTools(tools, reply))
            .await
            .map_err(|_| unavailable().to_string())?;
        result.await.map_err(|_| unavailable().to_string())
    }

    pub(super) async fn codemode_store(
        &self,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, String> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(RoundRequest::CodemodeStore(reply))
            .await
            .map_err(|_| unavailable().to_string())?;
        result.await.map_err(|_| unavailable().to_string())
    }

    pub(super) async fn commit_codemode_store(
        &self,
        writes: phi_codemode::StoreWrites,
    ) -> Result<(), String> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(RoundRequest::CommitCodemodeStore(writes, reply))
            .await
            .map_err(|_| unavailable().to_string())?;
        result.await.map_err(|_| unavailable().to_string())
    }

    pub(crate) async fn context(
        &self,
        trigger: CompactionTrigger,
        target: crate::context::HistoryTarget,
    ) -> Result<RequestContext, PhiFailure> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(RoundRequest::Context(trigger, target, reply))
            .await
            .map_err(|_| unavailable())?;
        result.await.map_err(|_| unavailable())?
    }

    async fn commit_input(
        &self,
        prompt: PreparedTurnPrompt,
        commit: AgentInputCommit,
    ) -> Result<bool, PhiFailure> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(RoundRequest::CommitInput(prompt, commit, reply))
            .await
            .map_err(|_| unavailable())?;
        result.await.map_err(|_| unavailable())
    }

    async fn recover_provider(
        &self,
        recovery: ProviderRecovery,
        failed_assistant: Option<String>,
        delay: std::time::Duration,
    ) -> Result<RecoveryDecision, PhiFailure> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(RoundRequest::RecoverProvider {
                recovery,
                failed_assistant,
                delay,
                reply,
            })
            .await
            .map_err(|_| unavailable())?;
        result.await.map_err(|_| unavailable())?
    }

    async fn end_turn(
        &self,
        turn: crate::core::lifecycle::AgentTurnEvent,
    ) -> Result<(), LoopError> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(RoundRequest::EndTurn(turn, reply))
            .await
            .map_err(|_| prompt_error(unavailable().into()))?;
        result.await.map_err(|_| prompt_error(unavailable().into()))
    }

    pub(crate) async fn complete(
        &self,
        response: String,
        budget: CompletionBudget,
    ) -> Result<CompletionDecision, PhiFailure> {
        let (reply, result) = oneshot::channel();
        self.0
            .send(RoundRequest::Complete(response, budget, reply))
            .await
            .map_err(|_| unavailable())?;
        result.await.map_err(|_| unavailable())?
    }
}

fn unavailable() -> PhiFailure {
    PhiFailure::new(
        PhiFailureKind::Internal,
        "Agent execution owner is unavailable",
        None,
    )
}

pub(crate) type AgentInputCommit =
    Box<dyn FnOnce(&mut Transcript, &PreparedTurnPrompt) -> bool + Send + Sync>;

pub(crate) struct AgentSteerSubmission {
    pub(crate) prompt: PreparedTurnPrompt,
    pub(crate) before_dispatch: Box<dyn FnOnce() -> anyhow::Result<()> + Send>,
    pub(crate) commit: Option<AgentInputCommit>,
}

struct AgentSteerState {
    accepting: bool,
    reservations: usize,
    steering: VecDeque<AgentSteerSubmission>,
}

pub(crate) struct AgentSteerMailbox {
    state: Mutex<AgentSteerState>,
    changed: tokio::sync::Notify,
    drain_mode: QueuedSubmissionDrainMode,
}

pub(crate) struct AgentSteerReservation {
    mailbox: Arc<AgentSteerMailbox>,
    active: bool,
}

impl AgentSteerMailbox {
    pub(crate) fn new(drain_mode: QueuedSubmissionDrainMode) -> Self {
        Self {
            state: Mutex::new(AgentSteerState {
                accepting: true,
                reservations: 0,
                steering: VecDeque::new(),
            }),
            changed: tokio::sync::Notify::new(),
            drain_mode,
        }
    }

    pub(crate) fn reserve(self: &Arc<Self>) -> anyhow::Result<Option<AgentSteerReservation>> {
        let mut state = self.state()?;
        if !state.accepting {
            return Ok(None);
        }
        state.reservations += 1;
        Ok(Some(AgentSteerReservation {
            mailbox: self.clone(),
            active: true,
        }))
    }

    pub(crate) fn has_pending(&self) -> anyhow::Result<bool> {
        Ok(!self.state()?.steering.is_empty())
    }

    pub(crate) fn drain(&self) -> anyhow::Result<Vec<AgentSteerSubmission>> {
        let mut state = self.state()?;
        Ok(drain_steering(&mut state.steering, self.drain_mode))
    }

    pub(crate) fn remove_queued_inputs(
        &self,
        ids: &[crate::core::turn::SubmissionId],
    ) -> anyhow::Result<Vec<crate::core::turn::SubmissionId>> {
        let mut state = self.state()?;
        let mut removed_ids = Vec::new();
        state.steering.retain(|submission| {
            if submission.commit.is_none()
                && let Some(id) = &submission.prompt.submission_id
                && ids.contains(id)
            {
                removed_ids.push(id.clone());
                return false;
            }
            true
        });
        Ok(removed_ids)
    }

    pub(crate) async fn drain_or_close(&self) -> anyhow::Result<Vec<AgentSteerSubmission>> {
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self.state()?;
                if !state.steering.is_empty() {
                    return Ok(drain_steering(&mut state.steering, self.drain_mode));
                }
                if state.reservations == 0 {
                    state.accepting = false;
                    return Ok(Vec::new());
                }
            }
            changed.await;
        }
    }

    pub(crate) async fn close_and_take_pending(&self) -> anyhow::Result<Vec<AgentSteerSubmission>> {
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self.state()?;
                state.accepting = false;
                if state.reservations == 0 {
                    return Ok(state.steering.drain(..).collect());
                }
            }
            changed.await;
        }
    }

    fn state(&self) -> anyhow::Result<std::sync::MutexGuard<'_, AgentSteerState>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("agent control mailbox is unavailable"))
    }
}

fn drain_steering(
    steering: &mut VecDeque<AgentSteerSubmission>,
    mode: QueuedSubmissionDrainMode,
) -> Vec<AgentSteerSubmission> {
    match mode {
        QueuedSubmissionDrainMode::OneAtATime => steering.pop_front().into_iter().collect(),
        QueuedSubmissionDrainMode::AllPending => steering.drain(..).collect(),
    }
}

impl AgentSteerReservation {
    pub(crate) fn commit(mut self, submission: AgentSteerSubmission) -> anyhow::Result<()> {
        let mut state = self.mailbox.state()?;
        state.reservations -= 1;
        state.steering.push_back(submission);
        self.active = false;
        self.mailbox.changed.notify_one();
        Ok(())
    }
}

impl Drop for AgentSteerReservation {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Ok(mut state) = self.mailbox.state() {
            state.reservations -= 1;
            self.mailbox.changed.notify_one();
        }
    }
}

pub struct AgentRunner {
    pub(crate) tool_policy: Option<crate::permission::execution_scope::OuterTurnPolicy>,
    pub event_rx: mpsc::Receiver<AgentEvent>,
    pub(crate) round_requests: Option<mpsc::Receiver<RoundRequest>>,
    pub(crate) steering: Arc<AgentSteerMailbox>,
    pub(crate) task: tokio::task::JoinHandle<()>,
}

impl AgentRunner {
    pub fn abort(&self) {
        if let Some(policy) = &self.tool_policy {
            policy.retire();
        }
        self.task.abort();
    }

    pub(crate) fn reserve_steer(&self) -> anyhow::Result<Option<AgentSteerReservation>> {
        self.steering.reserve()
    }
}

impl Drop for AgentRunner {
    fn drop(&mut self) {
        self.abort();
    }
}

#[derive(Default)]
struct ProviderRecoveryState {
    retries: usize,
    overflow_recovered: bool,
    retry_cancelled: bool,
    retry_delay_exceeded: Option<(Duration, Duration)>,
}

impl ProviderRecoveryState {
    fn failure(&self, source: ProviderError) -> LoopError {
        LoopError::Provider {
            source,
            retries: self.retries,
            retry_cancelled: self.retry_cancelled,
            retry_delay_exceeded: self.retry_delay_exceeded,
        }
    }
}

struct UsageAnchor {
    request: CompletionRequest,
    input_tokens: u64,
}

impl UsageAnchor {
    fn estimate(&self, request: &CompletionRequest) -> anyhow::Result<Option<u64>> {
        // Only carry usage across append-only requests with the same provider input.
        if !request.chat_history.starts_with(&self.request.chat_history)
            || request.tools != self.request.tools
            || request.documents != self.request.documents
            || request.output_schema != self.request.output_schema
            || request.additional_params != self.request.additional_params
            || request.model != self.request.model
        {
            return Ok(None);
        }
        let tail = &request.chat_history[self.request.chat_history.len()..];
        Ok(Some(self.input_tokens.saturating_add(
            crate::context::estimate_history(tail.iter().map(Arc::as_ref))?,
        )))
    }
}

const DEFAULT_MAX_TURNS: usize = 100;
const MAX_PROVIDER_RETRIES: usize = 3;
const PROVIDER_RETRY_DELAY: Duration = Duration::from_secs(2);
const TRUNCATED_RESPONSE: &str = "provider response was truncated";

/// One inner agent-loop turn within a core turn: a model response and, when
/// requested, its tool batch whose results feed the next agent turn.
pub struct AgentTurn {
    pub id: String,
    pub index: usize,
}

impl AgentTurn {
    pub fn new(index: usize) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            index,
        }
    }
}

impl<M> AgenticLoop<M>
where
    M: GenerationModel + Clone + 'static,
{
    pub fn new(runtime: AgentRuntime<M>, hooks: &HookRegistry) -> Self {
        Self {
            max_turns: runtime.turn_limit().unwrap_or(DEFAULT_MAX_TURNS),
            runtime,
            hooks: hooks.clone(),
            interaction_scope: crate::core::event::CoreEventScope::default(),
            tool_policy: Default::default(),
        }
    }

    pub fn interaction_scope(mut self, scope: crate::core::event::CoreEventScope) -> Self {
        self.interaction_scope = scope;
        self
    }

    pub(crate) fn tool_policy(mut self, policy: crate::core::turn::TurnToolPolicy) -> Self {
        self.tool_policy = policy;
        self
    }

    async fn prepare_request(
        &mut self,
        control: &RoundControl,
        turn: &AgentTurn,
        trigger: CompactionTrigger,
        usage: Option<&UsageAnchor>,
    ) -> Result<(PreparedGeneration<M>, Option<crate::context::RequestBudget>), LoopError> {
        let target = crate::context::HistoryTarget {
            provider: self.runtime.provider_id().to_owned(),
            api: self.runtime.provider_api(),
            model: self.runtime.model_id().to_owned(),
        };
        let context = control.context(trigger, target.clone()).await?;
        self.runtime
            .restore_loaded_tools(context.loaded_tools)
            .await
            .map_err(prompt_error)?;
        let compacted = context.compaction.is_some();
        if let Some(compaction) = context.compaction {
            compaction.publish(&self.hooks).await;
        }
        let dynamic_context = emit_context(&self.hooks, &turn.id).await;
        let dynamic_context = crate::context::dynamic_context_message(&dynamic_context);
        let build_request = async |mut messages: Vec<RequestMessage>| {
            let prompt_index = messages.len().checked_sub(1).ok_or_else(|| {
                prompt_error(anyhow::anyhow!("canonical request context is empty"))
            })?;
            if let Some(context) = &dynamic_context {
                messages.insert(prompt_index, context.clone().into());
            }
            self.runtime
                .request(messages)
                .await
                .map_err(LoopError::from)
        };
        let (mut request, mut guard_scopes) = build_request(context.messages).await?;
        if let Some(budget) = context.budget {
            let room = budget.input_room(&request);
            let estimate = usage
                .map(|usage| usage.estimate(&request))
                .transpose()
                .map_err(prompt_error)?
                .flatten();
            let exceeds = budget.exceeds(&request).map_err(prompt_error)?
                || estimate.is_some_and(|tokens| tokens > room);
            if exceeds && !compacted {
                let context = control
                    .context(CompactionTrigger::Budget(room), target)
                    .await?;
                if let Some(compaction) = context.compaction {
                    compaction.publish(&self.hooks).await;
                }
                (request, guard_scopes) = build_request(context.messages).await?;
            }
            if (compacted && exceeds) || budget.exceeds(&request).map_err(prompt_error)? {
                return Err(prompt_error(anyhow::anyhow!(
                    "estimated request context exceeds the model window after compaction and output reservation"
                )));
            }
        }
        Ok((
            self.runtime
                .prepare_generation(request, &guard_scopes, &self.hooks)?,
            context.budget,
        ))
    }

    fn lifecycle_run_event(&self) -> AgentRunEvent {
        AgentRunEvent {
            session_id: self
                .interaction_scope
                .session_id
                .as_ref()
                .map(ToString::to_string),
            agent_id: self
                .interaction_scope
                .agent_id
                .as_ref()
                .map(ToString::to_string),
            parent_agent_id: self
                .interaction_scope
                .parent_agent_id
                .as_ref()
                .map(ToString::to_string),
            parent_tool_call_id: self
                .interaction_scope
                .parent_tool_call_id
                .as_ref()
                .map(ToString::to_string),
        }
    }

    fn lifecycle_turn_event(&self, turn: &AgentTurn) -> AgentTurnEvent {
        AgentTurnEvent {
            run: self.lifecycle_run_event(),
            turn_id: turn.id.clone(),
            index: turn.index,
        }
    }

    pub fn spawn_events(self) -> AgentRunner {
        self.spawn_events_with_prompt(None)
    }

    pub(crate) fn spawn_events_with_prompt(
        mut self,
        system_prompt: Option<crate::core::lifecycle::BuildSystemPromptEvent>,
    ) -> AgentRunner {
        let (event_tx, event_rx) = mpsc::channel::<AgentEvent>(256);
        let steering = Arc::new(AgentSteerMailbox::new(
            crate::core::turn::QueuedSubmissionDrainMode::OneAtATime,
        ));
        let run_steering = steering.clone();
        let (control, round_requests) = RoundControl::channel();
        let scope = self.interaction_scope.clone();
        let policy = self
            .runtime
            .tools()
            .outer_turn_policy(self.tool_policy.clone());
        let active_policy = policy.clone();
        let task = tokio::spawn(policy.run(crate::core::interaction::with_interaction_scope(
            scope,
            async move {
                if let Some(event) = system_prompt {
                    let prompt = crate::context::finalize_system_prompt(&self.hooks, event).await;
                    self.runtime = self.runtime.system_prompt(Some(prompt));
                } else {
                    self.runtime.prepare_system_prompt(&self.hooks).await;
                }
                let result = self
                    .run_events(event_tx.clone(), run_steering, control)
                    .await
                    .map_err(|error| {
                        phi_failure(
                            error,
                            self.runtime.provider_id(),
                            self.runtime.provider_api(),
                        )
                    });
                if let Err(failure) = &result {
                    emit_stop_failure(&self.hooks, &failure.message).await;
                }
                emit_agent_end(&self.hooks, self.lifecycle_run_event()).await;
                let event = match result {
                    Ok((response, usage)) => AgentEvent::RunFinished {
                        response: response.into(),
                        usage,
                    },
                    Err(failure) => AgentEvent::Error(failure),
                };
                let _ = event_tx.send(event).await;
            },
        )));

        AgentRunner {
            tool_policy: Some(active_policy),
            event_rx,
            round_requests: Some(round_requests),
            steering,
            task,
        }
    }

    async fn run_events(
        &mut self,
        event_tx: mpsc::Sender<AgentEvent>,
        steering: Arc<AgentSteerMailbox>,
        control: RoundControl,
    ) -> Result<(String, Usage), LoopError> {
        emit_agent_start(&self.hooks, self.lifecycle_run_event()).await;
        let mut total_usage = AccountedUsage::default();
        let mut usage_anchor = None;

        for turn_index in 0..self.max_turns {
            let can_continue = turn_index + 1 < self.max_turns;
            let turn = AgentTurn::new(turn_index);
            emit_agent_turn_start(&self.hooks, self.lifecycle_turn_event(&turn)).await;
            let mut recovery = ProviderRecoveryState::default();
            let mut context_trigger = CompactionTrigger::Inspect;
            let (text, tool_calls, finish_reason) = loop {
                let (request, budget) = self
                    .prepare_request(&control, &turn, context_trigger, usage_anchor.as_ref())
                    .await?;
                let output_limit = request.request().max_tokens;
                let usage_request = budget.map(|_| request.request().clone());
                emit_before_provider_request(&self.hooks, &turn.id).await;
                let attempt = 'attempt: {
                    let mut stream = match request
                        .start_with_cache_fallback(self.runtime.provider_api(), || {
                            self.hooks
                                .record_notices([crate::hooks::HookNotice::Warning {
                                    message: generation::cache_fallback_warning(
                                        self.runtime.provider_id(),
                                    ),
                                }]);
                        })
                        .await
                    {
                        Ok(stream) => stream,
                        Err(error) => {
                            break 'attempt Err(FailedAttempt::Provider {
                                error,
                                assistant_id: None,
                            });
                        }
                    };
                    let mut response_text = String::new();
                    let mut reasoning_text = String::new();
                    let mut reasoning_active = false;
                    let mut reasoning_parts = HashSet::new();
                    let mut emitted_tool_call_ids = HashSet::new();
                    let mut emitted_tool_calls = Vec::new();
                    let mut pending_display = String::new();
                    let mut display_index = 0;
                    let display_message_id = uuid::Uuid::new_v4().to_string();
                    let _ = event_tx
                        .send(AgentEvent::AssistantStarted {
                            id: CompactString::from(display_message_id.clone()),
                            execution: self.runtime.execution_facts(&stream.partial()),
                        })
                        .await;

                    let stream_error = loop {
                        let Some(item) = stream.next().await else {
                            break None;
                        };
                        let item = match item {
                            Ok(item) => item,
                            Err(error) => break Some(error),
                        };
                        let Item::Event(item) = item else {
                            continue;
                        };
                        match item {
                            StreamEvent::Text { text, .. } => {
                                if reasoning_active {
                                    let _ = event_tx.send(AgentEvent::ReasoningDone).await;
                                    reasoning_active = false;
                                }
                                response_text.push_str(&text);
                                let _ = event_tx
                                    .send(AgentEvent::AssistantDelta {
                                        original: text.clone().into(),
                                        display: "".into(),
                                    })
                                    .await;
                                flush_display_delta(
                                    &self.hooks,
                                    &event_tx,
                                    &turn.id,
                                    &display_message_id,
                                    &mut display_index,
                                    &mut pending_display,
                                    &text,
                                    false,
                                )
                                .await;
                            }
                            StreamEvent::End {
                                part,
                                content: AssistantContent::Reasoning(reasoning),
                            } if !reasoning_parts.contains(&part) => {
                                let text = reasoning.text;
                                if !text.is_empty() {
                                    if !reasoning_text.is_empty() {
                                        reasoning_text.push('\n');
                                    }
                                    reasoning_text.push_str(&text);
                                    reasoning_active = true;
                                    let _ = event_tx
                                        .send(AgentEvent::Reasoning(CompactString::from(
                                            reasoning_text.clone(),
                                        )))
                                        .await;
                                }
                            }
                            StreamEvent::Reasoning { part, text } => {
                                reasoning_parts.insert(part);
                                reasoning_text.push_str(&text);
                                reasoning_active = true;
                                let _ = event_tx
                                    .send(AgentEvent::Reasoning(CompactString::from(
                                        reasoning_text.clone(),
                                    )))
                                    .await;
                            }
                            StreamEvent::End {
                                content: AssistantContent::ToolCall(tool_call),
                                ..
                            } => {
                                if reasoning_active {
                                    let _ = event_tx.send(AgentEvent::ReasoningDone).await;
                                    reasoning_active = false;
                                }
                                emitted_tool_call_ids.insert(tool_call.id.clone());
                                emitted_tool_calls.push(tool_call.clone());
                                let _ = event_tx.send(tool_call_event(&tool_call)).await;
                            }
                            _ => {}
                        }
                    };

                    let partial_execution = self.runtime.execution_facts(&stream.partial());
                    let response = match stream_error {
                        Some(error) => Err(error),
                        None => stream.finish().await,
                    };
                    if response.is_ok() && reasoning_active {
                        let _ = event_tx.send(AgentEvent::ReasoningDone).await;
                    }
                    flush_display_delta(
                        &self.hooks,
                        &event_tx,
                        &turn.id,
                        &display_message_id,
                        &mut display_index,
                        &mut pending_display,
                        "",
                        true,
                    )
                    .await;
                    let format_attempt_error = |error: &ProviderError| {
                        provider_failure_message(
                            error,
                            &crate::provider::error_facts(error),
                            self.runtime.provider_id(),
                            self.runtime.provider_api(),
                        )
                        .into()
                    };
                    let response = match response {
                        Ok(response) => response,
                        Err(error) => {
                            let _ = event_tx
                                .send(AgentEvent::AssistantInterrupted {
                                    execution: partial_execution,
                                    turn_id: turn.id.clone().into(),
                                    provider: self.runtime.provider_id().into(),
                                    api: self.runtime.provider_api(),
                                    model: self.runtime.model_id().into(),
                                    error_message: format_attempt_error(&error),
                                })
                                .await;
                            fail_tool_calls(
                                &emitted_tool_calls,
                                &event_tx,
                                "provider response interrupted before tool execution",
                            )
                            .await;
                            break 'attempt Err(FailedAttempt::Provider {
                                error,
                                assistant_id: Some(display_message_id),
                            });
                        }
                    };
                    emit_after_provider_response(&self.hooks, &turn.id).await;

                    let choice = response.choice.clone();
                    let text = if response_text.is_empty() {
                        let text = generation::text_blocks(&choice)
                            .collect::<Vec<_>>()
                            .join("\n");
                        // Some adapters flatten reasoning into text; do not publish it again as an answer.
                        if text.trim() == reasoning_text.trim() {
                            String::new()
                        } else {
                            let _ = event_tx
                                .send(AgentEvent::AssistantDelta {
                                    original: text.clone().into(),
                                    display: "".into(),
                                })
                                .await;
                            flush_display_delta(
                                &self.hooks,
                                &event_tx,
                                &turn.id,
                                &display_message_id,
                                &mut display_index,
                                &mut pending_display,
                                &text,
                                true,
                            )
                            .await;
                            text
                        }
                    } else {
                        response_text
                    };
                    let tool_calls = collect_tool_calls(&choice);
                    for content in choice.iter() {
                        match content {
                            AssistantContent::ToolCall(call)
                                if !emitted_tool_call_ids.contains(&call.id) =>
                            {
                                let _ = event_tx.send(tool_call_event(call)).await;
                            }
                            AssistantContent::Image(image) => {
                                if let Some(source) = assistant_image_source(image) {
                                    let _ =
                                        event_tx.send(AgentEvent::AssistantImage { source }).await;
                                }
                            }
                            _ => {}
                        }
                    }
                    let canonical_content = transcript_content(&response.choice);
                    let mut execution = self.runtime.execution_facts(&response);
                    let usage = transcript_usage(
                        self.runtime.provider_id(),
                        self.runtime.provider_api(),
                        self.runtime.cost(),
                        &execution.observed_usage,
                        &text,
                    );
                    execution.estimated_output_tokens = usage.estimated_output_tokens();
                    let response_failure = generation::response_failure(&response)
                        .map(|(message, detail)| (message, ProviderError::Response(detail.into())));
                    let finish_reason = if response_failure.is_some() {
                        GenerationFinish::Unknown
                    } else {
                        GenerationFinish::from_reason(
                            response.finish_reason().as_ref(),
                            self.runtime.provider_api(),
                        )
                    };
                    if matches!(
                        finish_reason,
                        GenerationFinish::Stop | GenerationFinish::ToolCalls
                    ) && let Some(request) = usage_request
                        && let Some((input_tokens, _)) = self
                            .runtime
                            .provider_api()
                            .and_then(|api| execution.observed_usage.context_tokens(api))
                        && input_tokens > 0
                    {
                        usage_anchor = Some(UsageAnchor {
                            request,
                            input_tokens,
                        });
                    }
                    let constrained = matches!(finish_reason, GenerationFinish::Length)
                        && tool_calls.is_empty()
                        && emitted_tool_calls.is_empty()
                        && budget.zip(output_limit).is_some_and(|(budget, limit)| {
                            self.runtime
                                .provider_api()
                                .and_then(|api| execution.observed_usage.context_tokens(api))
                                .is_some_and(|tokens| budget.output_constrained(limit, tokens))
                        });
                    let stop_reason = CompactString::new(if response.aborted.is_some() {
                        "aborted"
                    } else if response.error.is_some() {
                        "error"
                    } else {
                        finish_reason.as_str()
                    });
                    let error_message = response_failure
                        .as_ref()
                        .filter(|_| stop_reason == "error")
                        .map(|(_, error)| format_attempt_error(error));
                    total_usage.record(&usage);
                    let _ = event_tx
                        .send(AgentEvent::AssistantFinished {
                            id: CompactString::from(display_message_id.as_str()),
                            execution,
                            turn_id: CompactString::from(turn.id.clone()),
                            provider: CompactString::from(self.runtime.provider_id()),
                            api: self.runtime.provider_api(),
                            model: CompactString::from(self.runtime.model_id()),
                            content: canonical_content,
                            response: CompactString::from(text.clone()),
                            display: CompactString::new(""),
                            usage: usage.into_usage(),
                            stop_reason,
                            error_message,
                            has_tool_calls: !tool_calls.is_empty(),
                        })
                        .await;

                    if let Some((message, error)) = response_failure {
                        fail_tool_calls(&tool_calls, &event_tx, message).await;
                        if response.aborted.is_some() {
                            control.end_turn(self.lifecycle_turn_event(&turn)).await?;
                            return Err(recovery.failure(error));
                        }
                        break 'attempt Err(FailedAttempt::Provider {
                            error,
                            assistant_id: Some(display_message_id),
                        });
                    }
                    if constrained {
                        break 'attempt Err(FailedAttempt::ContextLength(display_message_id));
                    }
                    Ok((text, tool_calls, finish_reason))
                };
                match attempt {
                    Ok(completed) => break completed,
                    Err(failed) => {
                        context_trigger = self
                            .recover_attempt(failed, &mut recovery, &control, &turn)
                            .await?;
                    }
                }
            };

            if !matches!(
                finish_reason,
                GenerationFinish::Stop | GenerationFinish::ToolCalls
            ) {
                let fallback = match &finish_reason {
                    GenerationFinish::Length => TRUNCATED_RESPONSE,
                    GenerationFinish::ContentFilter => "provider response was filtered",
                    _ => "provider response has an unknown finish reason",
                };
                fail_tool_calls(&tool_calls, &event_tx, fallback).await;
                control.end_turn(self.lifecycle_turn_event(&turn)).await?;
                if can_continue
                    && matches!(finish_reason, GenerationFinish::Length)
                    && !tool_calls.is_empty()
                    && !self.runtime.is_directed()
                {
                    dispatch_steering(steering.drain().map_err(prompt_error)?, &event_tx, &control)
                        .await?;
                    continue;
                }
                return Err(recovery.failure(ProviderError::Response(fallback.into())));
            }

            if tool_calls.is_empty() {
                control.end_turn(self.lifecycle_turn_event(&turn)).await?;
                if can_continue
                    && dispatch_steering(
                        steering.drain().map_err(prompt_error)?,
                        &event_tx,
                        &control,
                    )
                    .await?
                {
                    continue;
                }
                let decision = control
                    .complete(
                        text.clone(),
                        if can_continue {
                            CompletionBudget::Remaining
                        } else {
                            CompletionBudget::Exhausted
                        },
                    )
                    .await
                    .map_err(|failure| prompt_error(failure.into()))?;
                if can_continue
                    && dispatch_steering(
                        steering.drain().map_err(prompt_error)?,
                        &event_tx,
                        &control,
                    )
                    .await?
                {
                    continue;
                }
                match decision {
                    CompletionDecision::Continue(prompt) => {
                        self.runtime
                            .validate_turn_policy(&prompt.tool_policy)
                            .map_err(|error| prompt_error(error.into()))?;
                        let policy = prompt.tool_policy.clone();
                        let committed = control
                            .commit_input(
                                prompt,
                                Box::new(|transcript, prompt| {
                                    prompt.commit(transcript);
                                    true
                                }),
                            )
                            .await
                            .map_err(|failure| prompt_error(failure.into()))?;
                        if !committed {
                            return Err(prompt_error(anyhow::anyhow!(
                                "completion feedback was not committed"
                            )));
                        }
                        crate::permission::execution_scope::OuterTurnPolicy::merge_active(&policy);
                        continue;
                    }
                    CompletionDecision::Finish | CompletionDecision::Stop => {}
                }
                if can_continue {
                    let pending = steering.drain_or_close().await.map_err(prompt_error)?;
                    if dispatch_steering(pending, &event_tx, &control).await? {
                        continue;
                    }
                }
                notify_completion(&self.hooks, &text);
                return Ok((text, total_usage.into_usage()));
            }

            let batch = self
                .execute_tool_batch(&tool_calls, &event_tx, &control)
                .await;

            let batch_result = emit_post_tool_batch(
                &self.hooks,
                ToolBatchEvent {
                    tool_calls: batch.iter().map(ToolBatchItem::lifecycle_value).collect(),
                },
            )
            .await;
            let delegation_failure = if self.runtime.is_directed() {
                batch.iter().find_map(ToolBatchItem::failure)
            } else {
                None
            };
            control.end_turn(self.lifecycle_turn_event(&turn)).await?;
            if let Some(error) = delegation_failure {
                return Err(prompt_error(anyhow::anyhow!(error)));
            }

            let directed_background = self.runtime.is_directed()
                && self.runtime.directed_mode()
                    != Some(crate::harness::manager::preparation::DelegationMode::Foreground);
            let terminate = !batch.is_empty() && batch.iter().all(ToolBatchItem::terminates);
            if batch_result.block || directed_background || terminate {
                if terminate && !batch_result.block && !directed_background && can_continue {
                    let pending = steering.drain_or_close().await.map_err(prompt_error)?;
                    if dispatch_steering(pending, &event_tx, &control).await? {
                        continue;
                    }
                }
                let response = batch_result.reason.unwrap_or_default();
                notify_completion(&self.hooks, &response);
                return Ok((response, total_usage.into_usage()));
            }

            if can_continue {
                let pending = steering.drain().map_err(prompt_error)?;
                dispatch_steering(pending, &event_tx, &control).await?;
            }
        }

        Err(LoopError::MaxTurns(self.max_turns))
    }

    async fn recover_attempt(
        &self,
        failed: FailedAttempt,
        recovery: &mut ProviderRecoveryState,
        control: &RoundControl,
        turn: &AgentTurn,
    ) -> Result<CompactionTrigger, LoopError> {
        let (error, assistant_id, constrained) = match failed {
            FailedAttempt::Provider {
                error,
                assistant_id,
            } => (error, assistant_id, false),
            FailedAttempt::ContextLength(id) => (
                ProviderError::Response(TRUNCATED_RESPONSE.into()),
                Some(id),
                true,
            ),
        };
        let facts = crate::provider::agent_error_facts(&error, self.runtime.provider_api());
        let overflow = constrained || facts.context_overflow;
        let retryable = facts.retryable && recovery.retries < MAX_PROVIDER_RETRIES;
        if retryable {
            let limit = self.runtime.provider_retry_limit();
            recovery.retry_delay_exceeded = facts
                .retry_after
                .filter(|delay| *delay > limit)
                .map(|requested| (requested, limit));
        }
        let plan = if overflow && !recovery.overflow_recovered {
            recovery.overflow_recovered = true;
            Some((RecoveryReason::ContextOverflow, 1, 1, Duration::ZERO))
        } else if retryable && recovery.retry_delay_exceeded.is_none() {
            let delay = facts
                .retry_after
                .unwrap_or_else(|| PROVIDER_RETRY_DELAY * 2_u32.pow(recovery.retries as u32));
            recovery.retries += 1;
            Some((
                RecoveryReason::ProviderRetry,
                recovery.retries,
                MAX_PROVIDER_RETRIES,
                delay,
            ))
        } else {
            None
        };
        if let Some((reason, attempt, max_attempts, delay)) = plan {
            let event = ProviderRecovery {
                reason,
                attempt,
                max_attempts,
                delay_ms: delay.as_millis() as u64,
                provider: self.runtime.provider_id().into(),
                model: self.runtime.model_id().into(),
            };
            match control
                .recover_provider(event, assistant_id, delay)
                .await
                .map_err(|error| prompt_error(error.into()))?
            {
                RecoveryDecision::Compact(failed) => {
                    return Ok(CompactionTrigger::Overflow(failed));
                }
                RecoveryDecision::Retry(RetryBackoff {
                    deadline,
                    cancelled,
                }) => {
                    tokio::select! {
                        biased;
                        Ok(()) = cancelled => recovery.retry_cancelled = true,
                        _ = tokio::time::sleep_until(deadline) => return Ok(CompactionTrigger::Inspect),
                    }
                }
                RecoveryDecision::Disabled => {}
            }
        }
        control.end_turn(self.lifecycle_turn_event(turn)).await?;
        Err(recovery.failure(error))
    }
}

async fn dispatch_steering(
    steering: Vec<AgentSteerSubmission>,
    event_tx: &mpsc::Sender<AgentEvent>,
    control: &RoundControl,
) -> Result<bool, LoopError> {
    let mut dispatched = false;
    for steer in steering {
        dispatched |= dispatch_steer(steer, event_tx, control).await?;
    }
    Ok(dispatched)
}

async fn dispatch_steer(
    steer: AgentSteerSubmission,
    event_tx: &mpsc::Sender<AgentEvent>,
    control: &RoundControl,
) -> Result<bool, LoopError> {
    if let Err(error) = (steer.before_dispatch)() {
        if let Some(submission_id) = steer.prompt.submission_id {
            let _ = event_tx
                .send(AgentEvent::SubmissionDiscarded { submission_id })
                .await;
        }
        return Err(prompt_error(error));
    }
    let prompt = steer.prompt;
    if let Some(commit) = steer.commit {
        let submission_id = prompt.submission_id.clone();
        let committed = control
            .commit_input(prompt, commit)
            .await
            .map_err(|failure| prompt_error(failure.into()))?;
        if !committed && let Some(submission_id) = submission_id {
            let _ = event_tx
                .send(AgentEvent::SubmissionDiscarded { submission_id })
                .await;
        }
        return Ok(committed);
    }
    crate::permission::execution_scope::OuterTurnPolicy::merge_active(&prompt.tool_policy);
    let _ = event_tx
        .send(AgentEvent::UserInputInjected {
            submission_id: prompt.submission_id,
            prompt: CompactString::from(prompt.prompt),
            source: prompt.source,
            contexts: prompt.contexts,
            content: prompt.user_content.clone(),
        })
        .await;
    Ok(true)
}

fn prompt_error(error: anyhow::Error) -> LoopError {
    ProviderError::request(error).into()
}

fn phi_failure(
    error: LoopError,
    provider_id: &str,
    api: Option<crate::provider::ProviderApi>,
) -> PhiFailure {
    match &error {
        LoopError::Provider {
            source: error,
            retries,
            retry_cancelled,
            retry_delay_exceeded,
        } => {
            if let Some(failure) = generation::telemetry_block_failure(error) {
                return failure;
            }
            let facts = crate::provider::error_facts(error);
            let kind = completion_failure_kind(facts.kind);
            let message = provider_failure_message(error, &facts, provider_id, api);
            let message = match retry_delay_exceeded {
                Some((requested, limit)) => format!(
                    "provider requested a {requested:?} retry wait (limit {limit:?}); retry skipped: {message}"
                ),
                None => message,
            };
            let mut failure = PhiFailure::new(kind, message, facts.status);
            failure.retry_attempts = std::num::NonZeroUsize::new(*retries);
            failure.retry_cancelled = *retry_cancelled;
            failure
        }
        LoopError::Local(failure) => failure.clone(),
        LoopError::MaxTurns(_) => {
            PhiFailure::new(PhiFailureKind::MaxTurns, error.to_string(), None)
        }
    }
}

fn provider_failure_message(
    error: &ProviderError,
    facts: &crate::provider::ProviderErrorFacts,
    provider_id: &str,
    api: Option<crate::provider::ProviderApi>,
) -> String {
    if completion_failure_kind(facts.kind) == PhiFailureKind::Internal {
        error.to_string()
    } else {
        crate::provider::failure_message(error, facts, provider_id, api)
    }
}

fn completion_failure_kind(kind: crate::provider::ProviderErrorKind) -> PhiFailureKind {
    use crate::provider::ProviderErrorKind;

    match kind {
        ProviderErrorKind::Authentication | ProviderErrorKind::AccessDenied => {
            PhiFailureKind::Authentication
        }
        ProviderErrorKind::RateLimited => PhiFailureKind::RateLimited,
        ProviderErrorKind::Unavailable => PhiFailureKind::ProviderUnavailable,
        ProviderErrorKind::Rejected => PhiFailureKind::ProviderRejected,
        ProviderErrorKind::InvalidResponse => PhiFailureKind::InvalidResponse,
        ProviderErrorKind::InvalidRequest => PhiFailureKind::Internal,
        ProviderErrorKind::Unknown => PhiFailureKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::*;
    use crate::core::lifecycle::UserPromptSubmitSource;
    use crate::core::turn::PreparedTurnPrompt;
    use crate::transcript::UserContentBlock;
    #[test]
    fn compaction_usage_anchor_requires_unchanged_request_prefix() {
        let original = CompletionRequest::new("original").preamble("instructions");
        let anchor = UsageAnchor {
            request: original.clone(),
            input_tokens: 10_000,
        };
        let mut next = original;
        next.chat_history
            .push(Arc::new(Message::user("next input")));
        assert_eq!(anchor.estimate(&next).unwrap(), Some(10_002));
        next.chat_history[0] = Arc::new(Message::system("compacted or edited"));
        assert_eq!(anchor.estimate(&next).unwrap(), None);
    }

    #[derive(Clone, Copy)]
    enum ReplyEnd {
        Stop,
        Length,
        Truncated,
        Pending,
        Failed,
        RetryableFailure,
        Unauthorized,
        Aborted,
        Unknown,
    }

    #[derive(Clone)]
    struct RelayModel {
        end: ReplyEnd,
        usage: rig::completion::Usage,
        raw: serde_json::Value,
        requests: Arc<Mutex<Vec<rig::completion::CompletionRequest>>>,
    }

    impl GenerationModel for RelayModel {
        async fn completion(
            &self,
            request: rig::completion::CompletionRequest,
        ) -> Result<rig::completion::CompletionResponse, ProviderError> {
            self.stream(request).await?.finish().await
        }

        async fn stream(
            &self,
            request: rig::completion::CompletionRequest,
        ) -> Result<rig::streaming::CompletionStream, ProviderError> {
            use rig::completion::{CompletionResponse, FinishReason};
            use rig::message::{Origin, Reasoning};
            use rig::streaming::{CompletionStream, Part, PartKind, Relayed};

            let attempt = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request);
                requests.len()
            };
            if matches!(self.end, ReplyEnd::Unauthorized) {
                return Err(ProviderError::from_http_response(
                    http::StatusCode::UNAUTHORIZED,
                    r#"{"error":{"message":"Login expired. Authorization: Bearer fixture-access-token; chatgpt-account-id=fixture-account","code":"token_expired"}}"#,
                ));
            }
            let reasoning = AssistantContent::Reasoning(Reasoning::new("thinking"));
            let text = AssistantContent::text("answer");
            let mut origin = Origin::new("openai.chat", "test", "test");
            origin.response_id = Some("provider-response".into());
            let mut events = vec![Ok(Relayed::Origin(origin.clone()))];
            for event in [
                StreamEvent::Start {
                    part: Part::new(0),
                    kind: PartKind::Reasoning,
                    name: None,
                },
                StreamEvent::Reasoning {
                    part: Part::new(0),
                    text: "thinking".into(),
                },
                StreamEvent::End {
                    part: Part::new(0),
                    content: reasoning.clone(),
                },
                StreamEvent::Start {
                    part: Part::new(1),
                    kind: PartKind::Text,
                    name: None,
                },
                StreamEvent::Text {
                    part: Part::new(1),
                    text: "answer".into(),
                },
                StreamEvent::End {
                    part: Part::new(1),
                    content: text.clone(),
                },
            ] {
                events.push(Ok(Relayed::Item(Item::Event(event))));
            }
            if !matches!(self.end, ReplyEnd::Truncated | ReplyEnd::Pending) {
                let mut response = CompletionResponse::new(
                    vec![reasoning, text],
                    self.usage,
                    origin,
                    self.raw.clone(),
                )
                .with_finish_reason(match self.end {
                    ReplyEnd::Length => FinishReason::Length,
                    ReplyEnd::Unknown => FinishReason::Other("unknown".into()),
                    _ => FinishReason::Stop,
                });
                if matches!(self.end, ReplyEnd::Failed) {
                    response.error = Some("provider failure".into());
                }
                if matches!(self.end, ReplyEnd::RetryableFailure) && attempt == 1 {
                    response.error = Some("model is at capacity".into());
                }
                if matches!(self.end, ReplyEnd::Aborted) {
                    response.error = Some("model is at capacity".into());
                    response.aborted = Some("provider aborted".into());
                }
                events.push(Ok(Relayed::Done(Arc::new(response))));
            }
            let events = futures::stream::iter(events);
            if matches!(self.end, ReplyEnd::Pending) {
                Ok(CompletionStream::relay(
                    "test",
                    Box::pin(events.chain(futures::stream::pending())),
                ))
            } else {
                Ok(CompletionStream::relay("test", Box::pin(events)))
            }
        }
    }

    async fn relay_events(
        end: ReplyEnd,
        api: crate::provider::ProviderApi,
        output_tokens: Option<u64>,
        hooks: &HookRegistry,
    ) -> (Vec<AgentEvent>, usize, usize) {
        use crate::provider::ProviderApi;

        let mut raw = serde_json::Value::Null;
        let normalized_output = match api {
            ProviderApi::GeminiGenerateContent => output_tokens.map(|output| output + 3),
            ProviderApi::OpenAiCompletions | ProviderApi::DeepSeekChat => {
                raw = serde_json::json!({"usage": {"prompt_tokens": 11, "total_tokens": 18}});
                if let Some(output) = output_tokens {
                    raw["usage"]["completion_tokens"] = serde_json::json!(output);
                }
                Some(output_tokens.unwrap_or(7))
            }
            _ => output_tokens,
        };
        let usage = rig::completion::Usage::new()
            .input_tokens(if api == ProviderApi::AnthropicMessages {
                16
            } else {
                11
            })
            .output_tokens(normalized_output)
            .cached_input_tokens(3)
            .cache_creation_input_tokens(2)
            .reasoning_tokens(3);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let runtime = AgentRuntime::new(
            RelayModel {
                end,
                usage,
                raw,
                requests: requests.clone(),
            },
            None,
            crate::tools::ToolCatalogBuilder::new(false)
                .build()
                .unwrap(),
        )
        .usage_model("test", "test")
        .history_policy(api, crate::provider::ProviderHistoryPolicy::Native);
        let mut runner = AgenticLoop::new(runtime, hooks).spawn_events();
        let mut rounds = runner.round_requests.take().unwrap();
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let completion_count = completed.clone();
        let host = tokio::spawn(async move {
            while let Some(request) = rounds.recv().await {
                match request {
                    RoundRequest::Context(_, _, reply) => {
                        let _ = reply.send(Ok(RequestContext {
                            messages: vec![Message::user("test").into()],
                            loaded_tools: Default::default(),
                            budget: None,
                            compaction: None,
                        }));
                    }
                    RoundRequest::EndTurn(_, reply) => {
                        let _ = reply.send(());
                    }
                    RoundRequest::Complete(_, _, reply) => {
                        completion_count.fetch_add(1, Ordering::SeqCst);
                        let _ = reply.send(Ok(CompletionDecision::Finish));
                    }
                    RoundRequest::RecoverProvider {
                        recovery,
                        delay,
                        reply,
                        ..
                    } => {
                        let decision = if recovery.reason == RecoveryReason::ProviderRetry {
                            RecoveryDecision::Retry(RetryBackoff::start(delay).0)
                        } else {
                            RecoveryDecision::Compact(None)
                        };
                        let _ = reply.send(Ok(decision));
                    }
                    _ => panic!("unexpected round request"),
                }
            }
        });
        let mut events = Vec::new();
        while let Some(event) = runner.event_rx.recv().await {
            if matches!(end, ReplyEnd::Pending)
                && matches!(&event, AgentEvent::AssistantDelta { original, .. } if original == "answer")
            {
                runner.abort();
            }
            events.push(event);
        }
        host.await.unwrap();
        let attempts = requests.lock().unwrap().len();
        (events, attempts, completed.load(Ordering::SeqCst))
    }

    #[tokio::test]
    async fn terminal_stream_error_enters_attempt_recovery() {
        let (events, attempts, completed) = relay_events(
            ReplyEnd::RetryableFailure,
            crate::provider::ProviderApi::OpenAiResponses,
            None,
            &HookRegistry::default(),
        )
        .await;
        assert_eq!((attempts, completed), (2, 1));
        assert!(matches!(
            events.last(),
            Some(AgentEvent::RunFinished { .. })
        ));
    }

    #[tokio::test]
    async fn completion_preserves_observation_and_accounting() {
        use crate::core::reducer::{CoreRunState, reduce_agent_event};
        use crate::provider::ProviderApi;
        use crate::transcript::{AgentMessage, TranscriptEntryKind};

        for (api, output_tokens) in [
            ProviderApi::OpenAiResponses,
            ProviderApi::OpenAiCompletions,
            ProviderApi::DeepSeekChat,
            ProviderApi::AnthropicMessages,
            ProviderApi::GeminiGenerateContent,
        ]
        .into_iter()
        .flat_map(|api| [Some(0), Some(7), None].map(|output| (api, output)))
        {
            let (events, attempts, completed) =
                relay_events(ReplyEnd::Stop, api, output_tokens, &HookRegistry::default()).await;
            assert_eq!((attempts, completed), (1, 1));
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, AgentEvent::Reasoning(_)))
                    .count(),
                1
            );
            assert!(events.iter().any(|event| matches!(event,
                AgentEvent::AssistantDelta { original, .. } if original == "answer"
            )));
            assert!(events.iter().any(|event| matches!(event,
            AgentEvent::AssistantFinished { execution, usage, response, .. }
                if execution.response_id.as_deref() == Some("provider-response")
                    && execution.observed_usage.output_tokens == output_tokens
                    && execution.estimated_output_tokens == output_tokens.is_none().then(|| Transcript::estimate_tokens("answer"))
                    && usage.input == 11
                    && usage.output == output_tokens.unwrap_or_else(|| Transcript::estimate_tokens("answer"))
                    && response == "answer"
        )));
            assert!(matches!(
                events.last(),
                Some(AgentEvent::RunFinished { .. })
            ));
            let mut transcript = Transcript::new();
            let mut state = CoreRunState::default();
            for event in events {
                reduce_agent_event(&mut transcript, &mut state, event);
            }
            let restored: Transcript =
                serde_json::from_value(serde_json::to_value(&transcript).unwrap()).unwrap();
            let TranscriptEntryKind::Message {
                message:
                    AgentMessage::Assistant {
                        execution, usage, ..
                    },
            } = &restored.entries.last().unwrap().kind
            else {
                panic!("missing assistant history")
            };
            assert_eq!(execution.observed_usage.input_tokens, Some(11), "{api:?}");
            assert_eq!(
                execution.observed_usage.output_tokens, output_tokens,
                "{api:?}"
            );
            assert_eq!(execution.observed_usage.cache_read_tokens, Some(3));
            assert_eq!(execution.observed_usage.cache_write_tokens, Some(2));
            assert_eq!(execution.observed_usage.reasoning_tokens, Some(3));
            let output = output_tokens.unwrap_or_else(|| Transcript::estimate_tokens("answer"));
            let input = if api == ProviderApi::AnthropicMessages {
                16
            } else {
                11
            };
            let reasoning = if api == ProviderApi::GeminiGenerateContent {
                3
            } else {
                0
            };
            assert_eq!(usage.total_tokens, input + output + reasoning);
            assert_eq!(restored.total_tokens, usage.output);
        }
    }

    #[tokio::test]
    async fn cancelling_native_relay_never_completes() {
        let (events, attempts, completed) = relay_events(
            ReplyEnd::Pending,
            crate::provider::ProviderApi::OpenAiResponses,
            Some(0),
            &HookRegistry::default(),
        )
        .await;
        assert_eq!((attempts, completed), (1, 0));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentEvent::AssistantDelta { .. }))
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            AgentEvent::AssistantFinished { .. } | AgentEvent::RunFinished { .. }
        )));
    }

    #[tokio::test(start_paused = true)]
    async fn native_relay_rejects_incomplete_and_truncated_completions() {
        for (end, expected_attempts) in [
            (ReplyEnd::Length, 1),
            (ReplyEnd::Failed, 1),
            (ReplyEnd::Aborted, 1),
            (ReplyEnd::Unknown, 1),
            (ReplyEnd::Truncated, MAX_PROVIDER_RETRIES + 1),
        ] {
            let (events, attempts, completed) = relay_events(
                end,
                crate::provider::ProviderApi::OpenAiResponses,
                Some(0),
                &HookRegistry::default(),
            )
            .await;
            assert_eq!((attempts, completed), (expected_attempts, 0));
            let Some((AgentEvent::Error(failure), preceding)) = events.split_last() else {
                panic!("expected a terminal failure");
            };
            assert!(!preceding.iter().any(|event| matches!(
                event,
                AgentEvent::RunFinished { .. } | AgentEvent::Error(_)
            )));
            if matches!(end, ReplyEnd::Failed) {
                assert!(failure.message.contains("provider failure"));
            }
            if matches!(end, ReplyEnd::Truncated) {
                assert_eq!(
                    failure.retry_attempts.map(std::num::NonZeroUsize::get),
                    Some(expected_attempts - 1)
                );
                assert_eq!(
                    failure.message,
                    "OpenAI Responses stream ended before a terminal response event"
                );
                assert!(
                    !events
                        .iter()
                        .any(|event| matches!(event, AgentEvent::AssistantFinished { .. }))
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, AgentEvent::AssistantInterrupted { .. }))
                        .count(),
                    expected_attempts
                );
            }
        }
    }

    #[tokio::test]
    async fn stop_failure_uses_the_terminal_diagnostic() {
        use crate::core::lifecycle::{LifecycleEvent, LifecycleEventKind};
        use crate::hooks::{HookHandler, HookHandlerFuture};

        #[derive(Default)]
        struct FailureHandler(Mutex<Vec<serde_json::Value>>);

        impl HookHandler for FailureHandler {
            fn handle<'a>(&'a self, event: &'a LifecycleEvent) -> HookHandlerFuture<'a> {
                if event.kind == LifecycleEventKind::StopFailure {
                    self.0.lock().unwrap().push(event.payload.clone());
                }
                Box::pin(async { Ok(None) })
            }
        }

        let handler = Arc::new(FailureHandler::default());
        let mut hooks = HookRegistry::default();
        hooks.register_handler(handler.clone());
        let (events, _, _) = relay_events(
            ReplyEnd::Unauthorized,
            crate::provider::ProviderApi::OpenAiResponses,
            None,
            &hooks,
        )
        .await;
        let Some(AgentEvent::Error(failure)) = events.last() else {
            panic!("expected a terminal failure");
        };
        assert_eq!(
            failure.message,
            "test error: Login expired. Authorization: [redacted]; chatgpt-account-id=[redacted]"
        );
        assert_eq!(
            *handler.0.lock().unwrap(),
            [serde_json::json!({"error": failure.message})]
        );
    }

    #[test]
    fn classifies_prompt_failures_and_retryability() {
        let phi_failure = |error| super::phi_failure(error, "openai", None);
        let max_turns = phi_failure(LoopError::MaxTurns(1));
        let internal = phi_failure(prompt_error(anyhow::anyhow!("steering unavailable")));
        let ambiguous_provider =
            phi_failure(ProviderError::Provider("provider error".into()).into());
        let unavailable = PhiFailure::new(
            PhiFailureKind::ProviderUnavailable,
            "provider unavailable",
            Some(503),
        );

        assert_eq!(max_turns.kind, PhiFailureKind::MaxTurns);
        assert!(!max_turns.is_retryable());
        assert_eq!(internal.kind, PhiFailureKind::Internal);
        assert_eq!(ambiguous_provider.kind, PhiFailureKind::Unknown);
        assert!(!ambiguous_provider.is_retryable());
        assert!(unavailable.is_retryable());
        for (status, expected) in [
            (
                http::StatusCode::UNAUTHORIZED,
                PhiFailureKind::Authentication,
            ),
            (http::StatusCode::FORBIDDEN, PhiFailureKind::Authentication),
            (
                http::StatusCode::TOO_MANY_REQUESTS,
                PhiFailureKind::RateLimited,
            ),
            (
                http::StatusCode::REQUEST_TIMEOUT,
                PhiFailureKind::ProviderUnavailable,
            ),
            (
                http::StatusCode::SERVICE_UNAVAILABLE,
                PhiFailureKind::ProviderUnavailable,
            ),
            (
                http::StatusCode::BAD_REQUEST,
                PhiFailureKind::ProviderRejected,
            ),
        ] {
            let failure = phi_failure(
                ProviderError::from_http_response(status, "context_length_exceeded").into(),
            );
            assert_eq!(failure.kind, expected);
            assert_eq!(failure.provider_status, Some(status.as_u16()));
        }
        for error in [
            ProviderError::Truncated,
            ProviderError::Stalled(std::time::Duration::from_secs(1)),
        ] {
            let failure = phi_failure(error.into());
            assert_eq!(failure.kind, PhiFailureKind::ProviderUnavailable);
            assert!(failure.is_retryable());
        }
    }

    #[tokio::test]
    async fn outer_turn_steer_unions_only_injected_intents_in_both_drain_modes() {
        use crate::core::turn::{QueuedSubmissionDrainMode, TurnToolPolicy};
        use crate::permission::checker::PermissionChecker;
        use crate::permission::execution_scope::OuterTurnPolicy;
        use std::sync::Mutex;

        for mode in [
            QueuedSubmissionDrainMode::OneAtATime,
            QueuedSubmissionDrainMode::AllPending,
        ] {
            let checker = Arc::new(Mutex::new(PermissionChecker::new(
                &Default::default(),
                None,
            )));
            let mailbox = Arc::new(AgentSteerMailbox::new(mode));
            for (id, policy) in [
                (
                    "allow",
                    TurnToolPolicy {
                        allowances: vec![("Read".into(), "**".into())],
                        ..Default::default()
                    },
                ),
                ("ordinary", TurnToolPolicy::default()),
                (
                    "remove",
                    TurnToolPolicy {
                        removals: vec!["read".into()],
                        ..Default::default()
                    },
                ),
            ] {
                mailbox
                    .reserve()
                    .unwrap()
                    .unwrap()
                    .commit(AgentSteerSubmission {
                        prompt: PreparedTurnPrompt {
                            hook_notices: Vec::new(),
                            submission_id: Some(id.into()),
                            prompt: id.into(),
                            source: UserPromptSubmitSource::Sdk,
                            contexts: Vec::new(),
                            user_content: vec![UserContentBlock::Text { text: id.into() }],
                            tool_policy: policy,
                        },
                        before_dispatch: Box::new(|| Ok(())),
                        commit: None,
                    })
                    .unwrap();
            }
            let initial = TurnToolPolicy {
                removals: vec!["Bash".into()],
                ..Default::default()
            };
            OuterTurnPolicy::new(Some(checker.clone()), initial)
                .run(async {
                    assert!(OuterTurnPolicy::current(&checker).allowances.is_empty());
                    let (sender, mut events) = mpsc::channel(4);
                    let pending = mailbox.drain().unwrap();
                    assert_eq!(
                        pending.len(),
                        if mode == QueuedSubmissionDrainMode::AllPending {
                            3
                        } else {
                            1
                        }
                    );
                    dispatch_steering(pending, &sender, &RoundControl::channel().0)
                        .await
                        .unwrap();
                    assert_eq!(OuterTurnPolicy::current(&checker).allowances.len(), 1);
                    loop {
                        let pending = mailbox.drain().unwrap();
                        if pending.is_empty() {
                            break;
                        }
                        dispatch_steering(pending, &sender, &RoundControl::channel().0)
                            .await
                            .unwrap();
                    }
                    let active = OuterTurnPolicy::current(&checker);
                    assert_eq!(active.removals, ["Bash", "Read"]);
                    assert_eq!(active.allowances, [("Read".into(), "**".into())]);
                    OuterTurnPolicy::merge_active(&active);
                    assert_eq!(OuterTurnPolicy::current(&checker), active);
                    assert_eq!(std::iter::from_fn(|| events.try_recv().ok()).count(), 3);
                    let failed = AgentSteerSubmission {
                        prompt: PreparedTurnPrompt {
                            hook_notices: Vec::new(),
                            submission_id: Some("failed-policy".into()),
                            prompt: "failed".into(),
                            source: UserPromptSubmitSource::Sdk,
                            contexts: Vec::new(),
                            user_content: Vec::new(),
                            tool_policy: TurnToolPolicy {
                                removals: vec!["Grep".into()],
                                ..Default::default()
                            },
                        },
                        before_dispatch: Box::new(|| Err(anyhow::anyhow!("dispatch rejected"))),
                        commit: None,
                    };
                    assert!(
                        dispatch_steer(failed, &sender, &RoundControl::channel().0)
                            .await
                            .is_err()
                    );
                    assert_eq!(OuterTurnPolicy::current(&checker), active);
                })
                .await;
        }
    }

    #[tokio::test]
    async fn peer_input_commit_keeps_policy() {
        use crate::core::turn::TurnToolPolicy;
        use crate::permission::checker::PermissionChecker;
        use crate::permission::execution_scope::OuterTurnPolicy;
        use std::sync::Mutex;

        for committed in [false, true] {
            let checker = Arc::new(Mutex::new(PermissionChecker::new(
                &Default::default(),
                None,
            )));
            OuterTurnPolicy::new(Some(checker.clone()), TurnToolPolicy::default())
                .run(async {
                    let submission = AgentSteerSubmission {
                        prompt: PreparedTurnPrompt {
                            hook_notices: Vec::new(),
                            submission_id: Some("peer-input".into()),
                            prompt: "peer context".into(),
                            source: UserPromptSubmitSource::Internal,
                            contexts: Vec::new(),
                            user_content: Vec::new(),
                            tool_policy: TurnToolPolicy {
                                allowances: vec![("Read".into(), "**".into())],
                                removals: vec!["Bash".into()],
                            },
                        },
                        before_dispatch: Box::new(|| Ok(())),
                        commit: Some(Box::new(move |transcript, prompt| {
                            if committed {
                                transcript.append_agent_message(&prompt.prompt);
                            }
                            committed
                        })),
                    };
                    let (sender, mut events) = mpsc::channel(1);
                    let (control, mut requests) = RoundControl::channel();
                    let (result, transcript) =
                        tokio::join!(dispatch_steer(submission, &sender, &control), async {
                            let RoundRequest::CommitInput(prompt, commit, reply) =
                                requests.recv().await.unwrap()
                            else {
                                panic!("expected actor commit request")
                            };
                            let mut transcript = Transcript::new();
                            reply.send(commit(&mut transcript, &prompt)).unwrap();
                            transcript
                        });
                    assert_eq!(result.unwrap(), committed);
                    assert_eq!(transcript.entries.len(), usize::from(committed));
                    assert_eq!(
                        OuterTurnPolicy::current(&checker),
                        TurnToolPolicy::default()
                    );
                    if committed {
                        assert!(events.try_recv().is_err());
                    } else {
                        assert!(matches!(events.try_recv(),
                            Ok(AgentEvent::SubmissionDiscarded { submission_id })
                                if submission_id == "peer-input"));
                    }
                })
                .await;
        }
    }

    #[tokio::test]
    async fn steering_runs_injection_hook_and_becomes_next_prompt() {
        let (event_tx, mut event_rx) = mpsc::channel(1);
        let injected = Arc::new(AtomicBool::new(false));
        let injection_flag = injected.clone();
        let steering = Arc::new(AgentSteerMailbox::new(
            crate::core::turn::QueuedSubmissionDrainMode::OneAtATime,
        ));
        steering
            .reserve()
            .unwrap()
            .unwrap()
            .commit(AgentSteerSubmission {
                prompt: PreparedTurnPrompt {
                    hook_notices: Vec::new(),
                    tool_policy: Default::default(),
                    submission_id: Some("steer-admission".into()),
                    prompt: "change direction".to_string(),
                    source: UserPromptSubmitSource::Interactive,
                    contexts: Vec::new(),
                    user_content: vec![UserContentBlock::Text {
                        text: "change direction".into(),
                    }],
                },
                before_dispatch: Box::new(move || {
                    injection_flag.store(true, Ordering::SeqCst);
                    Ok(())
                }),
                commit: None,
            })
            .unwrap();
        let pending = steering.drain().unwrap();
        let next = dispatch_steering(pending, &event_tx, &RoundControl::channel().0)
            .await
            .unwrap();

        assert!(next);
        assert!(injected.load(Ordering::SeqCst));
        assert!(matches!(
            event_rx.recv().await,
            Some(AgentEvent::UserInputInjected { submission_id: Some(id), prompt, .. })
                if id == "steer-admission" && prompt == "change direction"
        ));
        assert!(
            dispatch_steer(
                AgentSteerSubmission {
                    prompt: PreparedTurnPrompt {
                        hook_notices: Vec::new(),
                        tool_policy: Default::default(),
                        submission_id: Some("failed-steer".into()),
                        prompt: "discarded".into(),
                        source: UserPromptSubmitSource::Sdk,
                        contexts: Vec::new(),
                        user_content: vec![UserContentBlock::Text {
                            text: "discarded".into()
                        }],
                    },
                    before_dispatch: Box::new(|| Err(anyhow::anyhow!("dispatch failed"))),
                    commit: None,
                },
                &event_tx,
                &RoundControl::channel().0
            )
            .await
            .is_err()
        );
        assert!(matches!(event_rx.recv().await,
            Some(AgentEvent::SubmissionDiscarded { submission_id }) if submission_id == "failed-steer"));
    }

    proptest::proptest! {
        #[test]
        fn removal_never_reclaims_drained_inputs(
            selected in proptest::collection::vec(proptest::bool::ANY, 1..32),
            drain_first in proptest::bool::ANY,
            all_pending in proptest::bool::ANY,
        ) {
            let mode = if all_pending { QueuedSubmissionDrainMode::AllPending } else { QueuedSubmissionDrainMode::OneAtATime };
            let steering = Arc::new(AgentSteerMailbox::new(mode));
            let submit = |id: String| steering.reserve().unwrap().unwrap().commit(AgentSteerSubmission {
                prompt: PreparedTurnPrompt {
                    submission_id: Some(id), prompt: "queued".into(),
                    source: UserPromptSubmitSource::Sdk, contexts: Vec::new(), user_content: Vec::new(),
                    hook_notices: Vec::new(), tool_policy: Default::default(),
                },
                before_dispatch: Box::new(|| panic!("removal activated input")),
                commit: None,
            }).unwrap();
            for index in 0..selected.len() { submit(index.to_string()); }
            let drained = if drain_first { steering.drain().unwrap() } else { Vec::new() };
            let drained_ids = drained.iter().map(|input| input.prompt.submission_id.clone().unwrap()).collect::<Vec<_>>();
            let requested = selected.iter().enumerate().filter(|(_, selected)| **selected).map(|(index, _)| index.to_string()).collect::<Vec<_>>();
            let expected_removed = requested.iter()
                .filter(|id| !drained_ids.contains(id))
                .cloned()
                .collect::<Vec<_>>();
            let removed_ids = steering.remove_queued_inputs(&requested).unwrap();
            proptest::prop_assert_eq!(&removed_ids, &expected_removed);
            proptest::prop_assert!(steering.remove_queued_inputs(&requested).unwrap().is_empty());
            submit("new".into());
            let mut remaining = Vec::new();
            while steering.has_pending().unwrap() {
                remaining.extend(steering.drain().unwrap().into_iter().map(|input| input.prompt.submission_id.unwrap()));
            }
            let expected = (0..selected.len()).map(|index| index.to_string()).filter(|id| !drained_ids.contains(id) && !removed_ids.contains(id)).chain(std::iter::once("new".into())).collect::<Vec<_>>();
            proptest::prop_assert_eq!(&remaining, &expected);
            proptest::prop_assert_eq!(removed_ids.len() + drained_ids.len() + remaining.len(), selected.len() + 1);
        }
    }

    #[tokio::test]
    async fn steering_reservation_keeps_final_safe_point_open() {
        let steering = Arc::new(AgentSteerMailbox::new(
            crate::core::turn::QueuedSubmissionDrainMode::OneAtATime,
        ));
        let reservation = steering.reserve().unwrap().unwrap();
        let waiting = steering.clone();
        let drain = tokio::spawn(async move { waiting.drain_or_close().await.unwrap() });

        tokio::task::yield_now().await;
        assert!(!drain.is_finished());
        reservation
            .commit(AgentSteerSubmission {
                prompt: PreparedTurnPrompt {
                    hook_notices: Vec::new(),
                    submission_id: None,
                    tool_policy: Default::default(),
                    prompt: "reserved".to_string(),
                    source: UserPromptSubmitSource::Sdk,
                    contexts: Vec::new(),
                    user_content: vec![UserContentBlock::Text {
                        text: "reserved".into(),
                    }],
                },
                before_dispatch: Box::new(|| Ok(())),
                commit: None,
            })
            .unwrap();
        assert_eq!(drain.await.unwrap().len(), 1);
    }
}

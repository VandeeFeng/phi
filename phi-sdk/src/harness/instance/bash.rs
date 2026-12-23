use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::agent::tools::{BashOutputTail, BashRunEnd, ManagedBashOutput, ToolError};
use crate::core::event::{CoreEvent, CoreEventEnvelope, CoreEventScope, ToolOutputDetails};

const RECENT_EXECUTION_LIMIT: usize = 64;
const ACTIVE_EXECUTION_LIMIT: usize = 32;
const BACKGROUND_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_BACKGROUND_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Clone, Copy)]
pub(crate) enum BashLifetime {
    Interactive,
    Unattended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BashMode {
    Foreground,
    Background,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BashCompletion {
    Passive,
    #[default]
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BashStatus {
    Running,
    Completed,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BashExecution {
    pub id: String,
    pub turn_id: String,
    pub tool_call_id: String,
    pub command: String,
    pub mode: BashMode,
    #[serde(default)]
    pub completion: BashCompletion,
    pub status: BashStatus,
    /// Full-output file, created only when the output exceeds a preview limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_path: Option<PathBuf>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

/// A host-authorized shell command, not a model tool invocation.
pub struct ShellRun {
    pub execution: BashExecution,
    result: oneshot::Receiver<Result<BashReply, ToolError>>,
}

impl ShellRun {
    pub async fn wait(self) -> Result<(String, ToolOutputDetails), super::AgentInstanceError> {
        use super::AgentInstanceError;
        let reply = self
            .result
            .await
            .map_err(|_| AgentInstanceError::Unavailable)?;
        let source = match reply {
            Ok(BashReply::Finished(output, details)) => return Ok((output, details)),
            Ok(BashReply::Stopped { reason, output }) if output.is_empty() => {
                anyhow::anyhow!(reason)
            }
            Ok(BashReply::Stopped { reason, output }) => anyhow::anyhow!("{output}\n\n{reason}"),
            Err(error) => error.into(),
            Ok(BashReply::Background(_) | BashReply::ManualHandoff(_)) => {
                unreachable!("host shell retains its terminal reply")
            }
        };
        Err(AgentInstanceError::Operation { source })
    }
}

impl BashExecution {
    /// The host-shell projection uses its execution ID in place of a tool call ID.
    pub fn is_shell(&self) -> bool {
        self.turn_id.is_empty() && self.tool_call_id == self.id
    }
}

pub(crate) struct BashRequest {
    pub(crate) command: tokio::process::Command,
    pub(crate) description: String,
    pub(crate) scope: CoreEventScope,
    pub(crate) mode: BashMode,
    pub(crate) completion: BashCompletion,
    pub(crate) timeout: Option<Duration>,
    pub(crate) lifetime: BashLifetime,
    pub(crate) reply: oneshot::Sender<Result<BashReply, ToolError>>,
}

#[derive(Debug)]
pub(crate) enum BashReply {
    Finished(String, ToolOutputDetails),
    Stopped { reason: String, output: String },
    Background(BashExecution),
    ManualHandoff(BashExecution),
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BashStopReason {
    UserCancelled,
    InvocationInterrupted,
    OwnerEnded,
    AgentStopped,
    TimedOut,
}

impl BashStopReason {
    fn message(self) -> &'static str {
        match self {
            Self::UserCancelled => "Bash execution cancelled by the user",
            Self::InvocationInterrupted => "Bash invocation interrupted",
            Self::OwnerEnded => "Owning Agent run ended",
            Self::AgentStopped => "Agent stopped",
            Self::TimedOut => "Bash command timed out",
        }
    }
}

pub(crate) struct BashOutcome {
    pub(crate) execution: BashExecution,
    pub(crate) output: String,
    pub(crate) stop_reason: Option<BashStopReason>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BashSource {
    HostShell,
    AgentTool,
}

struct Execution {
    source: BashSource,
    view: BashExecution,
    scope: CoreEventScope,
    started_at: Option<(chrono::DateTime<chrono::Utc>, Instant)>,
    reply: Option<oneshot::Sender<Result<BashReply, ToolError>>>,
    deadline: Option<Instant>,
    wait_limit: Option<Duration>,
    background_limit: Option<Duration>,
    acknowledged: bool,
    observed_status: Option<BashStatus>,
    auto_background: bool,
    cancellation: watch::Sender<Option<String>>,
    output_tail: BashOutputTail,
    stop_reason: Option<BashStopReason>,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl Execution {
    fn cancel(&mut self, reason: BashStopReason) {
        if self.stop_reason.is_none() {
            self.stop_reason = Some(reason);
            self.cancellation
                .send_replace(Some(reason.message().into()));
        }
    }
}

enum WorkerMessage {
    OutputSpilled(String, PathBuf),
    Started(String, (chrono::DateTime<chrono::Utc>, Instant)),
    Finished {
        id: String,
        result: Result<BashRunEnd, ToolError>,
        finished_at: Instant,
    },
}

#[derive(Clone)]
pub struct BashOutputSubscription {
    changes: watch::Receiver<()>,
}

impl BashOutputSubscription {
    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.changes.changed().await
    }
}

#[derive(Default)]
struct BashFeedbackBatch {
    outcomes: VecDeque<BashOutcome>,
    running_ids: Vec<String>,
}

pub(crate) struct BashExecutions {
    output_changes: watch::Sender<()>,
    executions: VecDeque<Execution>,
    sender: mpsc::UnboundedSender<WorkerMessage>,
    receiver: mpsc::UnboundedReceiver<WorkerMessage>,
    outcomes: VecDeque<BashOutcome>,
    feedback_batch: BashFeedbackBatch,
    timing_events: Vec<CoreEventEnvelope>,
}

impl Default for BashExecutions {
    fn default() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            output_changes: watch::channel(()).0,
            executions: VecDeque::new(),
            sender,
            receiver,
            outcomes: VecDeque::new(),
            feedback_batch: BashFeedbackBatch::default(),
            timing_events: Vec::new(),
        }
    }
}

impl Drop for BashExecutions {
    fn drop(&mut self) {
        for execution in &self.executions {
            if let Some(worker) = &execution.worker {
                worker.abort();
            }
        }
    }
}

impl BashExecutions {
    pub(super) fn subscribe_output(&self) -> BashOutputSubscription {
        BashOutputSubscription {
            changes: self.output_changes.subscribe(),
        }
    }

    pub(crate) fn start(&mut self, request: BashRequest) {
        if request.reply.is_closed() {
            return;
        }
        let error = if request.scope.turn_id.is_none() {
            Some("Bash requires an active turn")
        } else if request.scope.parent_tool_call_id.is_none() {
            Some("Bash requires a tool-call identity")
        } else {
            self.admission_error()
        };
        if let Some(error) = error {
            let _ = request.reply.send(Err(ToolError::Msg(error.into())));
            return;
        }
        self.launch(BashSource::AgentTool, request);
    }

    pub(super) fn start_shell(
        &mut self,
        command: tokio::process::Command,
        description: String,
        scope: CoreEventScope,
    ) -> Result<ShellRun, String> {
        if let Some(error) = self.admission_error() {
            return Err(error.into());
        }
        let (reply, result) = oneshot::channel();
        let execution = self
            .launch(
                BashSource::HostShell,
                BashRequest {
                    command,
                    description,
                    scope,
                    mode: BashMode::Foreground,
                    completion: BashCompletion::Passive,
                    timeout: None,
                    lifetime: BashLifetime::Interactive,
                    reply,
                },
            )
            .clone();
        Ok(ShellRun { execution, result })
    }

    fn admission_error(&self) -> Option<&'static str> {
        (self
            .executions
            .iter()
            .filter(|entry| entry.view.status == BashStatus::Running)
            .count()
            >= ACTIVE_EXECUTION_LIMIT
            || self.outcomes.len() + self.feedback_batch.outcomes.len() >= RECENT_EXECUTION_LIMIT)
            .then_some("Bash execution limit reached")
    }

    fn launch(&mut self, source: BashSource, request: BashRequest) -> &BashExecution {
        let id = uuid::Uuid::new_v4().to_string();
        let scope = request.scope;
        let (turn_id, tool_call_id) = match source {
            BashSource::HostShell => (String::new(), id.clone()),
            BashSource::AgentTool => (
                scope.turn_id.as_deref().expect("validated turn").to_owned(),
                scope
                    .parent_tool_call_id
                    .as_deref()
                    .expect("validated tool call")
                    .to_owned(),
            ),
        };
        let (cancellation, cancelled) = watch::channel(None);
        let output_tail = BashOutputTail::default();
        let spill_sender = self.sender.clone();
        let spill_id = id.clone();
        let worker = tokio::spawn(run_execution(
            id.clone(),
            request.command,
            ManagedBashOutput {
                tail: output_tail.clone(),
                changes: self.output_changes.clone(),
                on_spill: Some(Box::new(move |path| {
                    let _ = spill_sender.send(WorkerMessage::OutputSpilled(spill_id, path));
                })),
            },
            cancelled,
            self.sender.clone(),
        ));
        let background_limit = match request.lifetime {
            BashLifetime::Interactive => None,
            BashLifetime::Unattended => Some(if request.mode == BashMode::Background {
                request
                    .timeout
                    .unwrap_or(BACKGROUND_TIMEOUT)
                    .min(MAX_BACKGROUND_TIMEOUT)
            } else {
                BACKGROUND_TIMEOUT
            }),
        };
        let auto_background = request.description.split_whitespace().next() != Some("sleep");
        let view = BashExecution {
            id,
            turn_id,
            tool_call_id,
            command: request.description,
            mode: request.mode,
            completion: request.completion,
            status: BashStatus::Running,
            output_path: None,
            exit_code: None,
            error: None,
        };
        &self
            .executions
            .push_back_mut(Execution {
                source,
                scope,
                started_at: None,
                view,
                reply: Some(request.reply),
                deadline: None,
                wait_limit: request.timeout,
                background_limit,
                acknowledged: false,
                observed_status: None,
                auto_background,
                cancellation,
                output_tail,
                stop_reason: None,
                worker: Some(worker),
            })
            .view
    }

    pub(crate) fn take_timing_events(&mut self) -> Vec<CoreEventEnvelope> {
        std::mem::take(&mut self.timing_events)
    }

    pub(crate) fn snapshots(&self) -> Vec<BashExecution> {
        self.executions
            .iter()
            .filter(|entry| entry.started_at.is_some() || entry.view.status != BashStatus::Running)
            .map(|entry| entry.view.clone())
            .collect()
    }

    pub(super) fn read_output(&self, id: &str) -> Option<String> {
        self.executions
            .iter()
            .find(|entry| entry.view.id == id)
            .map(|entry| entry.output_tail.text())
    }

    pub(crate) fn take_changes(&mut self) -> Vec<BashExecution> {
        self.executions
            .iter_mut()
            .filter_map(|entry| {
                if !entry.acknowledged || entry.observed_status == Some(entry.view.status) {
                    return None;
                }
                entry.observed_status = Some(entry.view.status);
                Some(entry.view.clone())
            })
            .collect()
    }

    pub(crate) fn pending(&self) -> bool {
        self.has_running() || !self.outcomes.is_empty() || !self.feedback_batch.outcomes.is_empty()
    }

    pub(super) fn running_background_ids(&self) -> Vec<String> {
        self.executions
            .iter()
            .filter(|entry| {
                entry.source == BashSource::AgentTool
                    && entry.started_at.is_some()
                    && entry.view.mode == BashMode::Background
                    && entry.view.status == BashStatus::Running
            })
            .map(|entry| entry.view.id.clone())
            .collect()
    }

    pub(crate) fn prepare_feedback_batch(&mut self) -> (&VecDeque<BashOutcome>, &[String]) {
        if self.feedback_batch.outcomes.is_empty() && !self.outcomes.is_empty() {
            self.feedback_batch = BashFeedbackBatch {
                outcomes: std::mem::take(&mut self.outcomes),
                running_ids: self.running_background_ids(),
            };
        }
        (
            &self.feedback_batch.outcomes,
            &self.feedback_batch.running_ids,
        )
    }

    pub(crate) fn take_feedback_batch(&mut self) -> VecDeque<BashOutcome> {
        std::mem::take(&mut self.feedback_batch).outcomes
    }

    pub(crate) fn take_outcomes(&mut self) -> VecDeque<BashOutcome> {
        let mut outcomes = self.take_feedback_batch();
        outcomes.append(&mut self.outcomes);
        outcomes
    }

    pub(crate) fn take_passive_outcomes(&mut self) -> VecDeque<BashOutcome> {
        let (passive, pending) = std::mem::take(&mut self.outcomes)
            .into_iter()
            .partition(|outcome| outcome.execution.completion == BashCompletion::Passive);
        self.outcomes = pending;
        passive
    }

    #[cfg(test)]
    pub(crate) fn next_outcome(&self) -> Option<&BashOutcome> {
        self.outcomes.front()
    }

    #[cfg(test)]
    pub(crate) fn take_outcome(&mut self) -> Option<BashOutcome> {
        self.outcomes.pop_front()
    }

    pub(crate) fn background(
        &mut self,
        id: &str,
        completion: Option<BashCompletion>,
    ) -> Result<BashExecution, String> {
        self.poll();
        let entry = self
            .executions
            .iter_mut()
            .find(|entry| entry.view.id == id)
            .ok_or_else(|| "Bash execution is unavailable".to_owned())?;
        if entry.view.status != BashStatus::Running {
            return Err("Bash execution has already ended".into());
        }
        if entry.started_at.is_none() {
            return Err("Bash execution is still starting".into());
        }
        acknowledge_background(entry, completion, &mut self.timing_events)?;
        Ok(entry.view.clone())
    }

    pub(crate) fn stop_shell(&mut self, id: &str) {
        self.stop_matching(id, |entry| {
            entry.source == BashSource::HostShell && entry.view.mode == BashMode::Foreground
        });
    }

    pub(crate) fn stop(&mut self, id: &str) -> Result<(), String> {
        self.stop_matching(id, |_| true)
            .then_some(())
            .ok_or_else(|| "Bash execution is unavailable".to_owned())
    }

    fn stop_matching(&mut self, id: &str, eligible: impl FnOnce(&Execution) -> bool) -> bool {
        self.poll();
        let Some(entry) = self.executions.iter_mut().find(|entry| entry.view.id == id) else {
            return false;
        };
        if entry.view.status == BashStatus::Running && eligible(entry) {
            entry.cancel(BashStopReason::UserCancelled);
        }
        true
    }

    pub(crate) fn discard_outcomes(&mut self) {
        self.outcomes.clear();
        self.feedback_batch = BashFeedbackBatch::default();
    }

    pub(crate) fn take_control_outcomes(&mut self) -> VecDeque<BashOutcome> {
        let (control, pending) =
            std::mem::take(&mut self.outcomes)
                .into_iter()
                .partition(|outcome| {
                    matches!(
                        outcome.stop_reason,
                        Some(
                            BashStopReason::UserCancelled
                                | BashStopReason::OwnerEnded
                                | BashStopReason::AgentStopped
                        )
                    )
                });
        self.outcomes = pending;
        control
    }

    pub(crate) fn has_running(&self) -> bool {
        self.executions
            .iter()
            .any(|entry| entry.view.status == BashStatus::Running)
    }

    pub(crate) fn cancel_all(&mut self) {
        for entry in &mut self.executions {
            if entry.view.status == BashStatus::Running {
                entry.cancel(BashStopReason::OwnerEnded);
            }
        }
    }

    pub(crate) fn cancel_foreground(&mut self, turn_id: Option<&str>) {
        for entry in &mut self.executions {
            if entry.view.mode == BashMode::Foreground
                && entry.view.status == BashStatus::Running
                && turn_id.is_none_or(|id| {
                    entry.source == BashSource::AgentTool
                        && entry.scope.turn_id.as_deref() == Some(id)
                })
            {
                entry.cancel(BashStopReason::InvocationInterrupted);
            }
        }
    }

    pub(crate) async fn shutdown(&mut self) -> VecDeque<BashOutcome> {
        for entry in &mut self.executions {
            if entry.view.status == BashStatus::Running {
                entry.cancel(BashStopReason::AgentStopped);
            }
        }
        for entry in &mut self.executions {
            if let Some(worker) = entry.worker.take() {
                let _ = worker.await;
            }
        }
        self.poll();
        self.take_outcomes()
    }

    pub(crate) fn poll(&mut self) {
        while let Ok(message) = self.receiver.try_recv() {
            match message {
                WorkerMessage::OutputSpilled(id, path) => {
                    if let Some(entry) =
                        self.executions.iter_mut().find(|entry| entry.view.id == id)
                    {
                        entry.view.output_path = Some(path);
                        // Persist the spill even if the command is still running.
                        entry.observed_status = None;
                    }
                }
                WorkerMessage::Started(id, started_at) => {
                    if let Some(entry) =
                        self.executions.iter_mut().find(|entry| entry.view.id == id)
                    {
                        entry.started_at = Some(started_at);
                        self.timing_events
                            .extend(execution_timing_event(entry, None));
                        entry.deadline = entry.wait_limit.map(|limit| Instant::now() + limit);
                        if entry.view.mode == BashMode::Background {
                            let _ = acknowledge_background(entry, None, &mut self.timing_events);
                        }
                    }
                }
                WorkerMessage::Finished {
                    id,
                    result,
                    finished_at,
                } => {
                    let Some(entry) = self.executions.iter_mut().find(|entry| entry.view.id == id)
                    else {
                        continue;
                    };
                    if !entry.acknowledged
                        && let Some(event) = execution_timing_event(entry, Some(finished_at))
                    {
                        self.timing_events.push(event);
                    }
                    match &result {
                        Ok(BashRunEnd::Exited(_, details)) => {
                            entry.view.exit_code = Some(details.exit_code);
                            entry.view.status = if details.exit_code == 0 {
                                BashStatus::Completed
                            } else {
                                BashStatus::Failed
                            };
                        }
                        Ok(BashRunEnd::Stopped { reason, .. }) => {
                            entry.view.status = BashStatus::Stopped;
                            entry.view.error = Some(reason.clone());
                        }
                        Err(error) => {
                            entry.view.status = BashStatus::Failed;
                            entry.view.error = Some(error.to_string());
                        }
                    }
                    if let Some(reply) = entry.reply.take() {
                        let _ = reply.send(result.map(|end| match end {
                            BashRunEnd::Exited(output, details) => {
                                BashReply::Finished(output, details)
                            }
                            BashRunEnd::Stopped { reason, output } => {
                                BashReply::Stopped { reason, output }
                            }
                        }));
                    } else if entry.acknowledged {
                        // Feedback already includes the execution's error field.
                        let (output, stop_reason) = match result {
                            Ok(BashRunEnd::Stopped { output, .. }) => (output, entry.stop_reason),
                            Ok(BashRunEnd::Exited(output, _)) => (output, None),
                            Err(_) => (String::new(), None),
                        };
                        self.outcomes.push_back(BashOutcome {
                            execution: entry.view.clone(),
                            output,
                            stop_reason,
                        });
                    }
                }
            }
        }
        for entry in &mut self.executions {
            if entry.view.status != BashStatus::Running {
                continue;
            }
            if entry.source == BashSource::AgentTool
                && entry.reply.as_ref().is_some_and(oneshot::Sender::is_closed)
            {
                entry.cancel(BashStopReason::InvocationInterrupted);
            } else if entry
                .deadline
                .is_some_and(|deadline| deadline <= Instant::now())
            {
                entry.deadline = None;
                if entry.view.mode == BashMode::Foreground
                    && entry.started_at.is_some()
                    && entry.auto_background
                {
                    let _ = acknowledge_background(entry, None, &mut self.timing_events);
                } else {
                    entry.cancel(BashStopReason::TimedOut);
                }
            }
        }
        while self.executions.len() > RECENT_EXECUTION_LIMIT {
            let Some(index) = self.executions.iter().position(|entry| {
                entry.view.status != BashStatus::Running
                    && (!entry.acknowledged || entry.observed_status == Some(entry.view.status))
            }) else {
                break;
            };
            self.executions.remove(index);
        }
    }
}

fn acknowledge_background(
    entry: &mut Execution,
    completion: Option<BashCompletion>,
    timing_events: &mut Vec<CoreEventEnvelope>,
) -> Result<(), String> {
    if entry.source == BashSource::HostShell {
        // Host commands retain their terminal reply across handoff and never generate Agent feedback.
        entry.view.mode = BashMode::Background;
    } else if let Some(reply) = entry.reply.take() {
        let mut view = entry.view.clone();
        view.mode = BashMode::Background;
        view.completion = completion.unwrap_or(view.completion);
        let result = if completion.is_some() {
            BashReply::ManualHandoff(view.clone())
        } else {
            BashReply::Background(view.clone())
        };
        if reply.send(Ok(result)).is_err() {
            entry.cancel(BashStopReason::InvocationInterrupted);
            return Err("Bash invocation was interrupted".into());
        }
        timing_events.extend(execution_timing_event(entry, Some(Instant::now())));
        entry.view = view;
        entry.acknowledged = true;
    } else {
        return Ok(());
    }
    entry.deadline = entry.background_limit.map(|limit| Instant::now() + limit);
    Ok(())
}

async fn run_execution(
    id: String,
    command: tokio::process::Command,
    output: ManagedBashOutput,
    cancellation: watch::Receiver<Option<String>>,
    sender: mpsc::UnboundedSender<WorkerMessage>,
) {
    let result = crate::agent::tools::run_managed_bash(
        command,
        output,
        || {
            let started_at = (chrono::Utc::now(), Instant::now());
            let _ = sender.send(WorkerMessage::Started(id.clone(), started_at));
        },
        cancellation,
    )
    .await;
    let _ = sender.send(WorkerMessage::Finished {
        id,
        result,
        finished_at: Instant::now(),
    });
}

fn execution_timing_event(
    entry: &Execution,
    finished_at: Option<Instant>,
) -> Option<CoreEventEnvelope> {
    let (started_at, start) = entry.started_at?;
    let duration_ms = finished_at.map(|finish| {
        finish
            .saturating_duration_since(start)
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
    });
    let mut scope = entry.scope.clone();
    scope.parent_tool_call_id = None;
    Some(CoreEventEnvelope {
        id: uuid::Uuid::new_v4().to_string().into(),
        emitted_at: chrono::Utc::now(),
        scope,
        event: CoreEvent::ToolExecutionTiming {
            id: entry.view.tool_call_id.clone().into(),
            started_at,
            duration_ms,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::Sandbox;

    struct Fixture {
        root: PathBuf,
        executions: BashExecutions,
    }

    impl Fixture {
        fn new() -> Self {
            let root =
                PathBuf::from("/tmp").join(format!("phi-bash-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            Self {
                root,
                executions: Default::default(),
            }
        }

        fn start(
            &mut self,
            command: &str,
            mode: BashMode,
        ) -> oneshot::Receiver<Result<BashReply, ToolError>> {
            let (reply, result) = oneshot::channel();
            self.executions.start(BashRequest {
                command: Sandbox::new(false, &self.root)
                    .unwrap()
                    .wrap_command(command),
                description: command.into(),
                scope: CoreEventScope {
                    turn_id: Some("turn".into()),
                    parent_tool_call_id: Some("call".into()),
                    ..Default::default()
                },
                mode,
                completion: BashCompletion::Resume,
                timeout: None,
                lifetime: BashLifetime::Interactive,
                reply,
            });
            result
        }

        async fn shutdown(&mut self) {
            tokio::time::timeout(Duration::from_secs(5), self.executions.shutdown())
                .await
                .expect("Bash test cleanup timed out");
        }

        async fn poll_until(&mut self, condition: impl Fn(&BashExecutions) -> bool) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    self.executions.poll();
                    if condition(&self.executions) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for execution in self.executions.snapshots() {
                if let Some(path) = execution.output_path {
                    let _ = std::fs::remove_file(path);
                }
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_reports_output_and_exit_status() {
        let mut fixture = Fixture::new();
        for (script, exit_code, expected) in [
            ("printf stdout", 0, &["stdout"][..]),
            ("printf stderr >&2", 0, &["stderr"][..]),
            (
                "printf stdout; printf stderr >&2; exit 3",
                3,
                &["stdout", "stderr", "Command exited with code 3"][..],
            ),
            (":", 0, &["(no output)"][..]),
        ] {
            let mut command = tokio::process::Command::new("/bin/sh");
            command.current_dir(&fixture.root).arg("-c").arg(script);
            let shell = fixture
                .executions
                .start_shell(command, script.into(), CoreEventScope::default())
                .unwrap();
            let id = shell.execution.id.clone();
            fixture
                .poll_until(|executions| {
                    executions.snapshots().iter().any(|execution| {
                        execution.id == id && execution.exit_code == Some(exit_code)
                    })
                })
                .await;
            let (output, details) = shell.wait().await.unwrap();
            assert_eq!(details.exit_code, exit_code, "{script}");
            for part in expected {
                assert!(output.contains(part), "{script}: {output:?}");
            }
        }
        assert!(fixture.executions.take_outcomes().is_empty());
    }

    #[test]
    fn legacy_projection_preserves_execution_source() {
        let shell: BashExecution = serde_json::from_value(serde_json::json!({
            "id": "execution",
            "turn_id": "",
            "tool_call_id": "execution",
            "command": "true",
            "mode": "background",
            "completion": "passive",
            "status": "completed",
        }))
        .unwrap();
        assert!(shell.is_shell());

        let agent = BashExecution {
            tool_call_id: "call".into(),
            ..shell
        };
        assert!(
            !agent.is_shell(),
            "a historical tool receipt can lack a turn ID"
        );
    }

    proptest::proptest! {
        #[test]
        fn feedback_batches_preserve_outcomes(
            batch_size in 1usize..16,
            arrivals in proptest::collection::vec(proptest::bool::ANY, 0..16),
        ) {
            let outcome = |index: usize, completion| BashOutcome {
                execution: BashExecution {
                    id: index.to_string(),
                    turn_id: "turn".into(),
                    tool_call_id: index.to_string(),
                    command: "true".into(),
                    mode: BashMode::Background,
                    completion,
                    status: BashStatus::Completed,
                    output_path: None,
                    exit_code: Some(0),
                    error: None,
                },
                output: index.to_string(),
                stop_reason: None,
            };
            let ids = |outcomes: &VecDeque<BashOutcome>| {
                outcomes.iter().map(|outcome| outcome.execution.id.clone()).collect::<Vec<_>>()
            };
            let mut executions = BashExecutions::default();
            executions.outcomes.extend(
                (0..batch_size).map(|index| outcome(index, BashCompletion::Resume))
            );
            let prepared = ids(executions.prepare_feedback_batch().0);
            for (index, passive) in arrivals.iter().enumerate() {
                executions.outcomes.push_back(outcome(
                    batch_size + index,
                    if *passive { BashCompletion::Passive } else { BashCompletion::Resume },
                ));
                proptest::prop_assert_eq!(&ids(executions.prepare_feedback_batch().0), &prepared);
            }
            let passive = executions.take_passive_outcomes();
            proptest::prop_assert!(passive.iter().all(|outcome| outcome.execution.completion == BashCompletion::Passive));
            proptest::prop_assert_eq!(ids(executions.prepare_feedback_batch().0), prepared);
            proptest::prop_assert!(executions.pending());
            let mut delivered = ids(&executions.take_outcomes());
            let expected = (0..batch_size).chain(
                arrivals.iter().enumerate().filter(|(_, passive)| !**passive)
                    .map(|(index, _)| batch_size + index)
            ).map(|index| index.to_string()).collect::<Vec<_>>();
            proptest::prop_assert_eq!(&delivered, &expected);
            delivered.extend(ids(&passive));
            delivered.sort();
            let mut all = (0..batch_size + arrivals.len()).map(|index| index.to_string()).collect::<Vec<_>>();
            all.sort();
            proptest::prop_assert_eq!(delivered, all);
            proptest::prop_assert!(!executions.pending());
        }
    }

    const GATED_COMMAND: &str = "printf ready; deadline=$((SECONDS + 5)); while ! test -f release; do (( SECONDS < deadline )) || exit 124; sleep 0.05; done; printf done";

    #[tokio::test]
    async fn terminal_changes_survive_pruning_and_shutdown() {
        for status in [
            BashStatus::Completed,
            BashStatus::Failed,
            BashStatus::Stopped,
        ] {
            let mut executions = BashExecutions::default();
            let (reply, _result) = oneshot::channel();
            let mut reply = Some(reply);
            for index in 0..=RECENT_EXECUTION_LIMIT {
                let starting = index == RECENT_EXECUTION_LIMIT;
                let initial_status = if index == 0 || starting {
                    BashStatus::Running
                } else {
                    BashStatus::Completed
                };
                executions.executions.push_back(Execution {
                    source: BashSource::AgentTool,
                    scope: CoreEventScope::default(),
                    started_at: (!starting).then(|| (chrono::Utc::now(), Instant::now())),
                    view: BashExecution {
                        id: index.to_string(),
                        turn_id: "turn".into(),
                        tool_call_id: "call".into(),
                        command: "command".into(),
                        mode: BashMode::Background,
                        completion: BashCompletion::Resume,
                        status: initial_status,
                        output_path: None,
                        exit_code: None,
                        error: None,
                    },
                    reply: if starting { reply.take() } else { None },
                    deadline: None,
                    wait_limit: None,
                    background_limit: None,
                    acknowledged: !starting,
                    observed_status: if starting { None } else { Some(initial_status) },
                    auto_background: true,
                    cancellation: watch::channel(None).0,
                    output_tail: BashOutputTail::default(),
                    stop_reason: None,
                    worker: None,
                });
            }
            executions
                .sender
                .send(WorkerMessage::Started(
                    RECENT_EXECUTION_LIMIT.to_string(),
                    (chrono::Utc::now(), Instant::now()),
                ))
                .unwrap();
            executions
                .sender
                .send(WorkerMessage::Finished {
                    id: "0".into(),
                    result: if status == BashStatus::Stopped {
                        Ok(BashRunEnd::Stopped {
                            reason: "execution stopped".into(),
                            output: String::new(),
                        })
                    } else {
                        Ok(BashRunEnd::Exited(
                            "result".into(),
                            ToolOutputDetails {
                                total_bytes: 6,
                                total_lines: 1,
                                truncation: None,
                                full_output_path: None,
                                exit_code: if status == BashStatus::Completed {
                                    0
                                } else {
                                    1
                                },
                            },
                        ))
                    },
                    finished_at: Instant::now(),
                })
                .unwrap();
            executions.shutdown().await;
            let changes = executions.take_changes();
            let terminal = changes
                .iter()
                .find(|execution| execution.id == "0")
                .expect("terminal execution must survive until its change is observed");
            assert_eq!(terminal.status, status);
            assert!(executions.take_changes().is_empty());
            assert!(executions.next_outcome().is_none());
            executions.poll();
            assert!(executions.snapshots().len() <= RECENT_EXECUTION_LIMIT);
        }
    }

    #[tokio::test]
    async fn late_bash_stop_keeps_worker_outcome_resumable() {
        let exited = BashRunEnd::Exited(
            "done".into(),
            ToolOutputDetails {
                total_bytes: 4,
                total_lines: 1,
                truncation: None,
                full_output_path: None,
                exit_code: 0,
            },
        );
        for (result, status) in [
            (Ok(exited), BashStatus::Completed),
            (
                Err(ToolError::Msg("output capture failed".into())),
                BashStatus::Failed,
            ),
        ] {
            let mut fixture = Fixture::new();
            let _reply = fixture.start("true", BashMode::Background);
            let executions = &mut fixture.executions;
            let entry = executions.executions.front().unwrap();
            let id = entry.view.id.clone();
            // Control when the actor sees the worker's terminal result.
            entry.worker.as_ref().unwrap().abort();
            executions
                .sender
                .send(WorkerMessage::Started(
                    id.clone(),
                    (chrono::Utc::now(), Instant::now()),
                ))
                .unwrap();
            executions.stop(&id).unwrap();
            executions
                .sender
                .send(WorkerMessage::Finished {
                    id,
                    result,
                    finished_at: Instant::now(),
                })
                .unwrap();
            executions.poll();

            assert!(executions.take_control_outcomes().is_empty());
            let outcome = executions.prepare_feedback_batch().0.front().unwrap();
            assert_eq!(outcome.execution.status, status);
            assert_eq!(outcome.execution.completion, BashCompletion::Resume);
            assert!(outcome.stop_reason.is_none());
            if status == BashStatus::Failed {
                assert_eq!(
                    outcome.execution.error.as_deref(),
                    Some("output capture failed")
                );
                assert!(outcome.output.is_empty());
            } else {
                assert_eq!(outcome.output, "done");
            }
            fixture.shutdown().await;
        }
    }

    #[tokio::test]
    async fn handoff_keeps_process_output_and_delivers_one_outcome() {
        let mut fixture = Fixture::new();
        let mut output = fixture.executions.subscribe_output();
        let result = fixture.start(GATED_COMMAND, BashMode::Foreground);
        fixture
            .poll_until(|executions| !executions.snapshots().is_empty())
            .await;
        let initial = fixture.executions.snapshots().remove(0);
        tokio::time::timeout(Duration::from_secs(5), output.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(initial.output_path.is_none());
        assert_eq!(
            fixture.executions.read_output(&initial.id).as_deref(),
            Some("ready")
        );
        fixture.executions.stop_shell(&initial.id);
        let background = fixture.executions.background(&initial.id, None).unwrap();
        let timing = fixture.executions.take_timing_events();
        let [start, handoff] = timing.as_slice() else {
            panic!("expected one start and one handoff event");
        };
        let CoreEvent::ToolExecutionTiming {
            id,
            started_at,
            duration_ms: None,
        } = &start.event
        else {
            panic!("expected start timing");
        };
        assert_eq!(id.as_str(), initial.tool_call_id);
        assert!(matches!(
            &handoff.event,
            CoreEvent::ToolExecutionTiming {
                id: handoff_id,
                started_at: handoff_start,
                duration_ms: Some(_),
            } if handoff_id == id && handoff_start == started_at
        ));
        assert_eq!(background.id, initial.id);
        assert!(background.output_path.is_none());
        assert!(matches!(
            result.await.unwrap().unwrap(),
            BashReply::Background(_)
        ));
        fixture.executions.cancel_foreground(Some(&initial.turn_id));
        assert_eq!(
            fixture.executions.snapshots()[0].status,
            BashStatus::Running
        );
        assert_eq!(
            fixture.executions.read_output(&background.id).as_deref(),
            Some("ready")
        );
        std::fs::write(fixture.root.join("release"), "").unwrap();
        tokio::time::timeout(Duration::from_secs(5), output.changed())
            .await
            .unwrap()
            .unwrap();
        fixture
            .poll_until(|executions| executions.snapshots()[0].status != BashStatus::Running)
            .await;
        let outcome = fixture.executions.take_outcome().unwrap();
        assert_eq!(outcome.execution.status, BashStatus::Completed);
        assert_eq!(outcome.output, "readydone");
        assert!(outcome.execution.output_path.is_none());
        assert!(fixture.executions.take_outcome().is_none());
        assert!(!fixture.executions.pending());
        assert!(fixture.executions.take_timing_events().is_empty());
        fixture.shutdown().await;
    }

    #[tokio::test]
    async fn cancelled_bash_preserves_spill_after_handoff() {
        let mut fixture = Fixture::new();
        let command = "printf 'ready\\n'; while ! test -f release; do sleep 0.05; done; for ((line=0; line<2000; line++)); do printf 'row\\n'; done; sleep 30";
        let result = fixture.start(command, BashMode::Foreground);
        fixture
            .poll_until(|executions| {
                executions.snapshots().first().is_some_and(|view| {
                    executions.read_output(&view.id).as_deref() == Some("ready\n")
                })
            })
            .await;
        let id = fixture.executions.snapshots().remove(0).id;
        let handoff = fixture.executions.background(&id, None).unwrap();
        assert!(handoff.output_path.is_none());
        assert!(matches!(
            result.await.unwrap().unwrap(),
            BashReply::Background(_)
        ));

        std::fs::write(fixture.root.join("release"), "").unwrap();
        fixture
            .poll_until(|executions| executions.snapshots()[0].output_path.is_some())
            .await;
        let running = fixture.executions.snapshots().remove(0);
        assert_eq!(running.status, BashStatus::Running);
        let path = running.output_path.unwrap();
        fixture.executions.stop(&id).unwrap();
        fixture
            .poll_until(|executions| executions.next_outcome().is_some())
            .await;
        let outcome = fixture.executions.take_outcome().unwrap();
        assert_eq!(outcome.execution.status, BashStatus::Stopped);
        assert_eq!(
            outcome.execution.error.as_deref(),
            Some(BashStopReason::UserCancelled.message())
        );
        assert!(outcome.output.contains("row\n"));
        assert!(
            !outcome
                .output
                .contains(BashStopReason::UserCancelled.message())
        );
        assert_eq!(
            outcome.execution.output_path.as_deref(),
            Some(path.as_path())
        );
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("ready\n{}", "row\n".repeat(2000))
        );
        fixture.shutdown().await;
    }

    #[tokio::test]
    async fn foreground_deadline_hands_off_except_sleep_commands() {
        for command in [GATED_COMMAND, "sleep 0; printf '%060000d' 0; sleep 30"] {
            let mut fixture = Fixture::new();
            let result = fixture.start(command, BashMode::Foreground);
            fixture
                .poll_until(|executions| {
                    executions
                        .snapshots()
                        .first()
                        .is_some_and(|view| command == GATED_COMMAND || view.output_path.is_some())
                })
                .await;
            fixture.executions.executions.front_mut().unwrap().deadline = Some(Instant::now());
            fixture.executions.poll();
            if command == GATED_COMMAND {
                let BashReply::Background(execution) = result.await.unwrap().unwrap() else {
                    panic!("expected automatic background handoff");
                };
                assert!(execution.output_path.is_none());
            } else {
                fixture.poll_until(|executions| !executions.pending()).await;
                let execution = fixture.executions.snapshots().remove(0);
                let path = execution.output_path.unwrap();
                let BashReply::Stopped { reason, output } = result.await.unwrap().unwrap() else {
                    panic!("expected stopped foreground Bash");
                };
                assert_eq!(execution.status, BashStatus::Stopped);
                assert!(output.starts_with('0'));
                assert!(output.contains(path.to_str().unwrap()));
                assert_eq!(reason, BashStopReason::TimedOut.message());
            }
            fixture.shutdown().await;
            fixture.shutdown().await;
            assert!(!fixture.executions.pending());
        }
    }

    #[tokio::test]
    async fn foreground_completion_does_not_schedule_background_feedback() {
        let mut fixture = Fixture::new();
        let result = fixture.start("printf result; exit 7", BashMode::Foreground);
        fixture.poll_until(|executions| !executions.pending()).await;
        let BashReply::Finished(text, details) = result.await.unwrap().unwrap() else {
            panic!("expected final result");
        };
        assert!(text.contains("result"));
        assert_eq!(details.exit_code, 7);
        assert!(details.truncation.is_none());
        let view = fixture.executions.snapshots().remove(0);
        assert_eq!(view.status, BashStatus::Failed);
        assert!(fixture.executions.background(&view.id, None).is_err());
        assert!(fixture.executions.take_outcome().is_none());
    }

    #[tokio::test]
    async fn dropped_foreground_waiter_stops_instead_of_backgrounding() {
        let mut fixture = Fixture::new();
        let result = fixture.start(GATED_COMMAND, BashMode::Foreground);
        fixture
            .poll_until(|executions| !executions.snapshots().is_empty())
            .await;
        drop(result);
        fixture.poll_until(|executions| !executions.pending()).await;
        assert_eq!(
            fixture.executions.snapshots()[0].status,
            BashStatus::Stopped
        );
        assert!(fixture.executions.take_outcome().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_waits_for_the_owned_shell_to_exit() {
        let mut fixture = Fixture::new();
        let result = fixture.start("printf '%s' $$ > pid; sleep 5; :", BashMode::Background);
        fixture
            .poll_until(|executions| {
                executions
                    .executions
                    .front()
                    .is_some_and(|entry| entry.acknowledged)
            })
            .await;
        let BashReply::Background(view) = result.await.unwrap().unwrap() else {
            panic!("expected receipt");
        };
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(fixture.root.join("pid")).await
                    && let Ok(pid) = text.parse::<i32>()
                {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        fixture.executions.stop(&view.id).unwrap();
        fixture
            .poll_until(|executions| executions.snapshots()[0].status == BashStatus::Stopped)
            .await;
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        fixture.shutdown().await;
    }

    #[tokio::test]
    async fn explicit_background_stop_and_shutdown_settle_workers() {
        let mut fixture = Fixture::new();
        let result = fixture.start(GATED_COMMAND, BashMode::Background);
        fixture
            .poll_until(|executions| {
                executions
                    .executions
                    .front()
                    .is_some_and(|entry| entry.acknowledged)
            })
            .await;
        let BashReply::Background(view) = result.await.unwrap().unwrap() else {
            panic!("expected receipt");
        };
        fixture.executions.stop(&view.id).unwrap();
        fixture
            .poll_until(|executions| executions.snapshots()[0].status == BashStatus::Stopped)
            .await;
        assert_eq!(
            fixture.executions.take_outcome().unwrap().execution.status,
            BashStatus::Stopped
        );
        fixture.executions.stop(&view.id).unwrap();
        let result = fixture.start(GATED_COMMAND, BashMode::Background);
        fixture
            .poll_until(|executions| {
                executions
                    .executions
                    .back()
                    .is_some_and(|entry| entry.acknowledged)
            })
            .await;
        assert!(matches!(
            result.await.unwrap().unwrap(),
            BashReply::Background(_)
        ));
        fixture.shutdown().await;
        assert!(!fixture.executions.pending());
        assert!(
            fixture
                .executions
                .snapshots()
                .iter()
                .all(|entry| entry.status == BashStatus::Stopped)
        );
    }
}

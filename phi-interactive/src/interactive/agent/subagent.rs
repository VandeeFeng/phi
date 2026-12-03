use std::time::{Duration, Instant};

use phi_sdk::agent_instance::AgentInstanceId;
use phi_sdk::interaction::InteractionEnvelope;
#[cfg(test)]
use phi_tui::BlockStatus;
use phi_tui::{KeyInput, NotifyKind, RuntimeEvent};

use crate::interactive::components::conversation::{BlockId, ConversationView, ThinkingBlocks};
use crate::interactive::components::input::{InputSurfaceKind, UiAction};
use crate::interactive::components::panel::activities;
use crate::interactive::render::RenderTarget;
#[cfg(test)]
use crate::interactive::state::SubagentStatus;
use crate::interactive::state::{SubagentView, UiState};
use crate::runtime::attachment::{AgentAttachment, AgentChanges};
use crate::session::{Session, SubagentChildLink, SubagentOutcome};

pub(crate) struct SubagentRun {
    link: SubagentChildLink,
    block: Option<BlockId>,
    detail_generation: Option<String>,
    source_retry_at: Option<Instant>,
    detail: Option<(Session, ConversationView)>,
    thinking: ThinkingBlocks,
    detail_pending: bool,
    compact_enabled: Option<bool>,
}

impl SubagentRun {
    fn new(state: &mut UiState, link: SubagentChildLink) -> Self {
        let mut run = Self {
            link,
            block: None,
            detail_generation: None,
            source_retry_at: None,
            detail: None,
            thinking: state.features.thinking_blocks,
            detail_pending: false,
            compact_enabled: None,
        };
        run.restore_summary(state);
        run
    }

    fn restore_summary(&mut self, state: &mut UiState) {
        self.block = status_target(state, &self.link);
        self.project_status(state);
    }

    fn project_status(&self, state: &mut UiState) {
        let view = SubagentView::from(&self.link);
        if let Some(block) = self.block {
            state
                .conversation
                .project_subagent_status(block, &view.name, view.status);
        }
        if let Some(current) = state
            .subagent_views
            .iter_mut()
            .find(|current| current.id == view.id)
        {
            *current = view;
        } else {
            state.subagent_views.push(view);
        }
    }

    fn apply_detail(&mut self, view: crate::runtime::SubagentView) -> anyhow::Result<bool> {
        let changed = refresh_detail(self, view.session, view.live_run.as_ref())?
            || self.compact_enabled != view.compact_enabled;
        self.compact_enabled = view.compact_enabled;
        self.detail_generation = view.generation_id;
        Ok(changed)
    }

    pub(crate) fn toggle_all_collapsible_blocks(&mut self) -> bool {
        self.detail
            .as_mut()
            .is_some_and(|(_, state)| state.toggle_all_collapsible_blocks())
    }

    pub(crate) fn is_working(&self) -> bool {
        self.link.outcome == SubagentOutcome::Running
    }
}

const MAX_INPUT_WAIT: Duration = Duration::from_millis(50);
const SOURCE_RETRY_DELAY: Duration = Duration::from_millis(250);

struct ChildObservation {
    attachment: AgentAttachment,
    changes: AgentChanges,
}

struct ChildRead {
    links: Vec<SubagentChildLink>,
    attachments: Vec<AgentAttachment>,
    detail: Option<(String, anyhow::Result<crate::runtime::SubagentView>)>,
}

#[derive(Default)]
pub(crate) struct SubagentProjection {
    runs: Vec<SubagentRun>,
    attachments: Vec<ChildObservation>,
    selected: Option<String>,
    parent_id: Option<AgentInstanceId>,
    registration: Option<phi_sdk::agent_manager::AgentRegistrationId>,
    changes: Option<AgentChanges>,
    pending: Option<tokio::task::JoinHandle<anyhow::Result<ChildRead>>>,
    discard_pending_details: bool,
}

impl Drop for SubagentProjection {
    fn drop(&mut self) {
        self.cancel_read();
    }
}

impl SubagentProjection {
    fn cancel_read(&mut self) {
        if let Some(task) = self.pending.take() {
            task.abort();
        }
        self.changes = None;
        self.discard_pending_details = false;
    }

    pub(crate) async fn poll(
        &mut self,
        main: &AgentAttachment,
        state: &mut UiState,
    ) -> anyhow::Result<bool> {
        self.reset_for(main.id());
        self.restore_projection(state);
        if !state.features.activities {
            return Ok(false);
        }
        let registration = main.registration_id()?;
        if self.registration != registration {
            self.cancel_read();
            self.attachments.clear();
            self.registration = registration;
        }
        if let Some(task) = &self.pending {
            if !task.is_finished() {
                return Ok(false);
            }
            let discard_details = std::mem::take(&mut self.discard_pending_details);
            let result = self.pending.take().unwrap().await;
            let read = match result {
                Ok(Ok(read)) => read,
                Ok(Err(error)) => {
                    self.cancel_read();
                    return Err(error);
                }
                Err(error) => {
                    self.cancel_read();
                    return Err(error.into());
                }
            };
            self.attachments.retain(|owner| {
                read.attachments
                    .iter()
                    .any(|current| current.id() == owner.attachment.id())
            });
            for attachment in read.attachments {
                if !self
                    .attachments
                    .iter()
                    .any(|owner| owner.attachment.id() == attachment.id())
                {
                    self.attachments.push(ChildObservation {
                        changes: attachment.subscribe_snapshot_changes(),
                        attachment,
                    });
                }
            }
            let mut changed = false;
            for link in read.links {
                changed |= self.project_summary(state, link);
            }
            if let Some((id, result)) = read.detail
                && !discard_details
                && self.selected.as_deref() == Some(id.as_str())
                && let Some(run) = self
                    .runs
                    .iter_mut()
                    .find(|run| run.link.child_agent_id == id)
            {
                let result = result
                    .and_then(|view| run.apply_detail(view).map(|applied| changed |= applied));
                match result {
                    Ok(()) => run.source_retry_at = None,
                    Err(error) => {
                        if run.source_retry_at.is_none() {
                            state.notify(
                                NotifyKind::Warning,
                                format!("failed to load subagent {id}: {error}"),
                            );
                            changed = true;
                        }
                        run.source_retry_at = Some(Instant::now() + SOURCE_RETRY_DELAY);
                    }
                }
            }
            return Ok(changed);
        }
        let initial = self.changes.is_none();
        let changes = self.changes.get_or_insert_with(|| main.subscribe_changes());
        let mut changed = initial | changes.changed();
        let child_changes: std::collections::HashSet<_> = self
            .attachments
            .iter_mut()
            .filter_map(|child| {
                child
                    .changes
                    .changed()
                    .then(|| child.attachment.id().clone())
            })
            .collect();
        changed |= !child_changes.is_empty();
        let now = Instant::now();
        let requested = if let Some(run) = self.active_mut()
            && run.source_retry_at.is_none_or(|retry| retry <= now)
        {
            let id = &run.link.child_agent_id;
            (child_changes.iter().any(|child| child.as_str() == id)
                || run.detail_pending
                || run.source_retry_at.is_some()
                || main.child_view_source_changed(id, run.detail_generation.as_deref())?)
            .then(|| id.clone())
        } else {
            None
        };
        if !changed && requested.is_none() {
            return Ok(false);
        }
        let attachments = self
            .attachments
            .iter()
            .map(|owner| owner.attachment.clone())
            .collect();
        let main = main.clone();
        self.pending = Some(tokio::spawn(async move {
            let links = main.subagents().await?;
            let attachments = read_child_attachments(&main, &links, attachments).await;
            let detail = if let Some(id) = requested {
                let view = main.subagent_view(&id).await;
                Some((id, view))
            } else {
                None
            };
            Ok(ChildRead {
                links,
                attachments,
                detail,
            })
        }));
        Ok(false)
    }

    #[cfg(test)]
    pub(crate) async fn settle(
        &mut self,
        main: &AgentAttachment,
        state: &mut UiState,
    ) -> anyhow::Result<bool> {
        let changed = self.poll(main, state).await?;
        if let Some(task) = &mut self.pending {
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
            return Ok(changed | self.poll(main, state).await?);
        }
        Ok(changed)
    }

    pub(crate) fn restore_summaries(&mut self, state: &mut UiState, parent: &Session) {
        self.reset_for(&AgentInstanceId::new(parent.id.as_str()));
        self.restore_projection(state);
        for link in &parent.children {
            let block = match self
                .runs
                .iter()
                .find(|run| run.link.child_agent_id == link.child_agent_id)
            {
                Some(run) => run.block,
                None => {
                    let run = SubagentRun::new(state, link.into());
                    let block = run.block;
                    self.runs.push(run);
                    block
                }
            };
            if let Some(block) = block {
                state.conversation.restore_subagent_position(block);
            }
        }
    }

    fn project_summary(&mut self, state: &mut UiState, link: SubagentChildLink) -> bool {
        let revision = state.conversation.projection_revision;
        if link.admission == phi_sdk::agents::SubagentAdmission::Pending {
            return false;
        }
        let Some(run) = self
            .runs
            .iter_mut()
            .find(|run| run.link.child_agent_id == link.child_agent_id)
        else {
            let run = SubagentRun::new(state, link);
            if run.link.mode == Some(phi_sdk::agent_manager::DelegationMode::Background) {
                notify_child_status(state, &run.link);
            }
            self.runs.push(run);
            return true;
        };
        let block = run.block.or_else(|| status_target(state, &link));
        if run.link != link || run.block != block {
            if run.is_working()
                && run.link.outcome != link.outcome
                && !block.is_some_and(|id| state.conversation.is_agent_tool(id))
            {
                notify_child_status(state, &link);
            }
            run.link = link;
            run.block = block;
            run.project_status(state);
        }
        state.conversation.projection_revision != revision
    }

    fn restore_projection(&mut self, state: &mut UiState) {
        if !self.runs.is_empty() && state.subagent_views.is_empty() {
            for run in &mut self.runs {
                run.restore_summary(state);
            }
            self.changes = None;
        }
    }

    fn reset_for(&mut self, id: &AgentInstanceId) {
        if self.parent_id.as_ref() != Some(id) {
            self.cancel_read();
            self.runs.clear();
            self.attachments.clear();
            self.selected = None;
            self.parent_id = Some(id.clone());
        }
    }

    #[cfg(test)]
    fn project_view(
        &mut self,
        state: &mut UiState,
        link: SubagentChildLink,
        view: crate::runtime::SubagentView,
    ) -> bool {
        let instance_id = link.child_agent_id.clone();
        let mut changed = self.project_summary(state, link);
        let Some(run) = self
            .runs
            .iter_mut()
            .find(|run| run.link.child_agent_id == instance_id)
        else {
            return changed;
        };
        if self.selected.as_deref() == Some(&instance_id) {
            changed |= run.apply_detail(view).unwrap();
        }
        changed
    }

    #[cfg(test)]
    pub(crate) async fn open(
        &mut self,
        id: String,
        main: &AgentAttachment,
        state: &mut UiState,
    ) -> anyhow::Result<bool> {
        let view = main.subagent_view(&id).await?;
        self.install_detail(state, view)
    }

    pub(in crate::interactive) fn install_detail(
        &mut self,
        state: &mut UiState,
        view: crate::runtime::SubagentView,
    ) -> anyhow::Result<bool> {
        let parent_id = view
            .session
            .creator_id()
            .ok_or_else(|| anyhow::anyhow!("child Session has no creator"))?;
        self.reset_for(parent_id);
        let id = view.link.child_agent_id.clone();
        if !self.runs.iter().any(|run| run.link.child_agent_id == id) {
            self.project_summary(state, view.link.clone());
        }
        let Some(run) = self
            .runs
            .iter_mut()
            .find(|run| run.link.child_agent_id == id)
        else {
            return Ok(false);
        };
        let live_source = view.generation_id.is_some();
        run.apply_detail(view)?;
        // Passive observation may have consumed live changes while the detail was loading.
        run.detail_pending = live_source;
        run.source_retry_at = None;
        self.discard_pending_details = self.pending.is_some();
        for run in &mut self.runs {
            if run.link.child_agent_id != id {
                run.detail = None;
            }
        }
        self.selected = Some(id);
        Ok(true)
    }

    pub(crate) fn switch_to_main(&mut self) {
        self.cancel_read();
        self.selected = None;
        for run in &mut self.runs {
            run.detail = None;
            run.detail_pending = false;
        }
    }

    pub(crate) fn active_subagent(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    pub(crate) fn active_mut(&mut self) -> Option<&mut SubagentRun> {
        let selected = self.selected.as_deref()?;
        self.runs
            .iter_mut()
            .find(|run| run.link.child_agent_id == selected)
    }

    pub(crate) async fn cancel(&mut self, id: &str, main: &AgentAttachment) -> anyhow::Result<()> {
        if !main.cancel_subagent(AgentInstanceId::new(id)).await? {
            let child = main.child_attachment(id).await?;
            if let Some(turn_id) = child.snapshot().active_turn_id {
                child.abort_turn(turn_id).await?;
            }
        }
        Ok(())
    }

    pub(crate) async fn interaction_owner(
        &self,
        main: &AgentAttachment,
        pending: Option<&InteractionEnvelope>,
    ) -> anyhow::Result<(AgentAttachment, Vec<InteractionEnvelope>)> {
        for owner in
            std::iter::once(main).chain(self.attachments.iter().map(|child| &child.attachment))
        {
            let requests = owner.pending_interactions().await?;
            let selected = match pending {
                Some(pending) => requests
                    .iter()
                    .any(|request| request.request_id == pending.request_id),
                None => !requests.is_empty(),
            };
            if selected {
                return Ok((owner.clone(), requests));
            }
        }
        Ok((main.clone(), Vec::new()))
    }

    pub(crate) fn render_target<'a>(
        &'a mut self,
        state: &'a mut UiState,
        parent: &'a Session,
    ) -> RenderTarget<'a> {
        if state.interaction.is_some() {
            return main_render_target(state, parent);
        }
        if let Some(run) = self.active_mut()
            && let Some((session, detail)) = &mut run.detail
        {
            return RenderTarget::Subagent {
                conversation: detail,
                session,
                compact_enabled: run.compact_enabled,
                terminal: state,
            };
        }
        main_render_target(state, parent)
    }

    pub(crate) fn advance_clocks(&mut self, state: &mut UiState, now: Instant) -> bool {
        let target = self
            .active_mut()
            .and_then(|run| run.detail.as_mut())
            .map(|(_, state)| state)
            .unwrap_or(&mut state.conversation);
        target.advance_clocks(now)
    }

    pub(crate) fn input_timeout(&self, state: &UiState, now: Instant) -> Duration {
        if state.runtime.render_due() || state.runtime.render_pending() {
            return Duration::ZERO;
        }
        let conversation = self
            .runs
            .iter()
            .find(|run| Some(run.link.child_agent_id.as_str()) == self.selected.as_deref())
            .and_then(|run| run.detail.as_ref())
            .map(|(_, view)| view)
            .unwrap_or(&state.conversation);
        conversation
            .next_clock_deadline()
            .into_iter()
            .map(|deadline| deadline.saturating_duration_since(now))
            .chain(state.runtime.render_wait_duration())
            .chain(std::iter::once(MAX_INPUT_WAIT))
            .min()
            .unwrap_or(MAX_INPUT_WAIT)
    }
}

fn main_render_target<'a>(state: &'a mut UiState, session: &'a Session) -> RenderTarget<'a> {
    RenderTarget::Main { state, session }
}

async fn read_child_attachments(
    main: &AgentAttachment,
    links: &[SubagentChildLink],
    mut attachments: Vec<AgentAttachment>,
) -> Vec<AgentAttachment> {
    let mut pending =
        live_child_links(main.clone(), links).collect::<std::collections::VecDeque<_>>();
    let mut visited = std::collections::HashSet::new();
    while let Some((parent, instance_id, id)) = pending.pop_front() {
        if !visited.insert(id.clone()) {
            continue;
        }
        let attachment = match attachments.iter().find(|owner| {
            owner.id() == &id
                && owner.snapshot().status != phi_sdk::agent_instance::AgentInstanceStatus::Stopped
        }) {
            Some(owner) => owner.clone(),
            None => {
                let Ok(owner) = parent.child_attachment(&instance_id).await else {
                    continue;
                };
                attachments.push(owner.clone());
                owner
            }
        };
        if let Ok(children) = attachment.subagents().await {
            pending.extend(live_child_links(attachment, &children));
        }
    }
    attachments.retain(|owner| {
        visited.contains(owner.id())
            && owner.snapshot().status != phi_sdk::agent_instance::AgentInstanceStatus::Stopped
    });
    attachments
}

fn live_child_links(
    parent: AgentAttachment,
    links: &[SubagentChildLink],
) -> impl Iterator<Item = (AgentAttachment, String, AgentInstanceId)> + '_ {
    links.iter().map(move |link| {
        (
            parent.clone(),
            link.child_agent_id.clone(),
            AgentInstanceId::new(link.child_agent_id.as_str()),
        )
    })
}

fn refresh_detail(
    run: &mut SubagentRun,
    mut child: Session,
    live: Option<&phi_sdk::agent_instance::LiveRunSnapshot>,
) -> anyhow::Result<bool> {
    run.detail_pending = true;
    let working = live.is_some() || run.is_working();
    let mut changed = true;
    if let Some((session, detail)) = &mut run.detail {
        let footer_changed = session.name != child.name
            || session.provider != child.provider
            || session.model != child.model
            || session.context_window != child.context_window
            || session.total_estimated_tokens != child.total_estimated_tokens;
        let previous = (
            detail.source().clone(),
            detail.projection_revision,
            detail.usage,
            detail.run_active_projection(),
        );
        detail.observe_child(&child, live, working)?;
        changed = footer_changed
            || previous
                != (
                    detail.source().clone(),
                    detail.projection_revision,
                    detail.usage,
                    detail.run_active_projection(),
                );
        crate::interactive::release_transcript_snapshot(&mut child);
        *session = child;
    } else {
        let mut detail = ConversationView::new(run.thinking);
        detail.observe_child(&child, live, working)?;
        crate::interactive::release_transcript_snapshot(&mut child);
        run.detail = Some((child, detail));
    }
    run.detail_pending = false;
    Ok(changed)
}

fn notify_child_status(state: &mut UiState, link: &SubagentChildLink) {
    let (kind, status) = match &link.outcome {
        SubagentOutcome::Running => (NotifyKind::Info, "running in background"),
        SubagentOutcome::Cancelled => (NotifyKind::Info, "stopped"),
        SubagentOutcome::Interrupted => (NotifyKind::Warning, "interrupted"),
        SubagentOutcome::Finished { is_error: true, .. } => (NotifyKind::Warning, "failed"),
        SubagentOutcome::Finished {
            is_error: false, ..
        } => (NotifyKind::Info, "finished"),
    };
    state.notify(
        kind,
        format!(
            "subagent {} ({}) {status}",
            link.display_name(),
            link.child_agent_id
        ),
    );
}

fn status_target(state: &mut UiState, link: &SubagentChildLink) -> Option<BlockId> {
    if link.mode == Some(phi_sdk::agent_manager::DelegationMode::Background) {
        return None;
    }
    state
        .conversation
        .subagent_status_target(link.parent_tool_call_id.as_deref(), &link.display_name())
}

pub(in crate::interactive) enum ActiveSubagentAction {
    None,
    Render,
    Quit,
}

pub(in crate::interactive) async fn handle_active_subagent_input(
    subagents: &mut SubagentProjection,
    agent_instance: &AgentAttachment,
    state: &mut UiState,
    event: &RuntimeEvent,
) -> anyhow::Result<Option<ActiveSubagentAction>> {
    if state.interaction.is_some()
        || state.bash_selector.is_some()
        || state.active_overlay.is_some()
    {
        return Ok(None);
    }
    let Some(owner) = subagents.active_subagent() else {
        return Ok(None);
    };
    state.input_surface.activate(
        &mut state.runtime,
        InputSurfaceKind::Subagent,
        phi_tui::InputContext::Transcript,
    );
    let key = match event {
        RuntimeEvent::Key(key) => match state.runtime.dispatch_key(key.clone()) {
            phi_tui::InputOutcome::Action(UiAction::SurfaceKey {
                surface: InputSurfaceKind::Subagent,
                key,
            }) => Some(key),
            _ => None,
        },
        RuntimeEvent::Resize => return Ok(Some(ActiveSubagentAction::Render)),
        RuntimeEvent::Idle | RuntimeEvent::TerminalFocus(_) => None,
    };
    if let Some(completion) = key.as_ref().and_then(activities::bash_handoff_key) {
        activities::open_current_bash(agent_instance, owner, completion, state).await;
        return Ok(Some(ActiveSubagentAction::Render));
    }
    match key {
        Some(KeyInput::Ctrl('t')) => {
            activities::toggle_tasks(state);
            Ok(Some(ActiveSubagentAction::Render))
        }
        _ => handle_subagent_key(key, subagents, agent_instance).await,
    }
}

pub(in crate::interactive) async fn handle_subagent_key(
    key: Option<KeyInput>,
    subagents: &mut SubagentProjection,
    agent_instance: &AgentAttachment,
) -> anyhow::Result<Option<ActiveSubagentAction>> {
    let Some(id) = subagents.active_subagent().map(str::to_string) else {
        return Ok(None);
    };
    match key {
        Some(KeyInput::Esc) => {
            subagents.switch_to_main();
            Ok(Some(ActiveSubagentAction::Render))
        }
        Some(KeyInput::Ctrl('c')) => {
            let is_working = subagents.active_mut().is_some_and(|run| run.is_working());
            if is_working {
                subagents.cancel(&id, agent_instance).await?;
                Ok(Some(ActiveSubagentAction::Render))
            } else {
                Ok(Some(ActiveSubagentAction::Quit))
            }
        }
        Some(KeyInput::Ctrl('o')) => {
            if let Some(run) = subagents.active_mut() {
                return Ok(Some(if run.toggle_all_collapsible_blocks() {
                    ActiveSubagentAction::Render
                } else {
                    ActiveSubagentAction::None
                }));
            }
            Ok(Some(ActiveSubagentAction::None))
        }
        Some(_) | None => Ok(Some(ActiveSubagentAction::None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use phi_sdk::transcript::{AgentMessage, ContentBlock, SharedText, TranscriptEntryKind, Usage};

    #[tokio::test]
    async fn child_reads_are_cancelled_on_root_change_and_drop() {
        for replace_root in [false, true] {
            let mut projection = SubagentProjection::default();
            projection.parent_id = Some(AgentInstanceId::new("old-root"));
            let task = tokio::spawn(std::future::pending::<anyhow::Result<ChildRead>>());
            let cancellation = task.abort_handle();
            projection.pending = Some(task);
            tokio::task::yield_now().await;
            assert!(!cancellation.is_finished());
            if replace_root {
                projection.reset_for(&AgentInstanceId::new("new-root"));
            }
            drop(projection);
            tokio::task::yield_now().await;
            assert!(cancellation.is_finished());
        }
    }

    #[test]
    fn terminal_wait_uses_render_and_clock_deadlines() {
        let mut state = UiState::default();
        state.runtime = phi_tui::TuiRuntime::new();
        let now = Instant::now();
        let manager = SubagentProjection::default();
        assert_eq!(manager.input_timeout(&state, now), MAX_INPUT_WAIT);
        assert_eq!(
            manager.input_timeout(&state, now + Duration::from_millis(90)),
            MAX_INPUT_WAIT
        );
        state.conversation.project_main_run_started();
        assert_eq!(
            manager.input_timeout(&state, state.conversation.next_clock_deadline().unwrap()),
            Duration::ZERO
        );
        state.runtime.request_immediate_render();
        assert_eq!(manager.input_timeout(&state, now), Duration::ZERO);
    }

    const INITIAL_TURN_ID: &str = "initial-turn";

    fn child_fixture(parent: &Session) -> (SubagentChildLink, Session) {
        let mut child = crate::session::new(
            &parent.provider,
            &parent.model,
            parent.context_window,
            &std::env::current_dir().unwrap(),
        );
        child.name = "agent:probe".into();
        child.working_dir = "/tmp/phi-child".into();
        child.bind_test_parent(&parent);
        let link = SubagentChildLink {
            child_session_id: child.id.clone(),
            child_agent_id: "child".into(),
            child_working_dir: child.working_dir.clone(),
            definition: Some("probe".into()),
            alias: None,
            parent_tool_call_id: Some("agent-call".into()),
            admission: phi_sdk::agents::SubagentAdmission::Accepted,
            outcome: SubagentOutcome::Running,
            mode: Some(phi_sdk::agent_manager::DelegationMode::Foreground),
        };
        (link, child)
    }

    #[test]
    fn terminal_notification_distinguishes_cancel_failure_and_success() {
        use phi_sdk::{CancellationReason, PhiFailure, PhiFailureKind};

        for (result, kind, label, status) in [
            (
                Err(PhiFailure::cancelled(
                    CancellationReason::UserRequested,
                    "cancelled",
                )),
                NotifyKind::Info,
                "stopped",
                SubagentStatus::Cancelled,
            ),
            (
                Err(PhiFailure::cancelled(
                    CancellationReason::Interrupted,
                    "interrupted",
                )),
                NotifyKind::Warning,
                "interrupted",
                SubagentStatus::Interrupted,
            ),
            (
                Err(PhiFailure::cancelled(
                    CancellationReason::AgentStopped,
                    "stopped",
                )),
                NotifyKind::Warning,
                "interrupted",
                SubagentStatus::Interrupted,
            ),
            (
                Err(PhiFailure::new(
                    PhiFailureKind::Cancelled,
                    "unknown source",
                    None,
                )),
                NotifyKind::Warning,
                "interrupted",
                SubagentStatus::Interrupted,
            ),
            (
                Err(PhiFailure::new(PhiFailureKind::Internal, "error", None)),
                NotifyKind::Warning,
                "failed",
                SubagentStatus::Failed,
            ),
            (
                Ok("done".into()),
                NotifyKind::Info,
                "finished",
                SubagentStatus::Success,
            ),
        ] {
            let parent =
                crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
            let (link, _) = child_fixture(&parent);
            let mut projection = SubagentProjection::default();
            let mut state = UiState::default();
            assert!(projection.project_summary(&mut state, link.clone()));
            let mut terminal = link;
            terminal.outcome = SubagentOutcome::from(&result);
            assert!(projection.project_summary(&mut state, terminal.clone()));
            assert!(!projection.project_summary(&mut state, terminal));
            assert_eq!(state.subagent_views[0].status, status);
            let notices = state
                .conversation
                .blocks
                .iter()
                .filter_map(|block| {
                    if let phi_tui::BlockBody::Notify(notice) = &block.block.body {
                        Some(notice)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(notices.len(), 1);
            assert_eq!(notices[0].kind, kind);
            assert!(notices[0].message.ends_with(&format!(" {label}")));
        }
    }

    #[test]
    fn background_agents_only_notify() {
        for call_id in [Some("agent-call"), Some("workflow-call"), None] {
            for outcome in [
                SubagentOutcome::Running,
                SubagentOutcome::Finished {
                    result: "done".into(),
                    is_error: false,
                },
            ] {
                let parent =
                    crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
                let (mut link, _) = child_fixture(&parent);
                link.parent_tool_call_id = call_id.map(str::to_owned);
                link.mode = Some(phi_sdk::agent_manager::DelegationMode::Background);
                link.outcome = outcome;
                let mut projection = SubagentProjection::default();
                let mut state = UiState::default();
                assert!(projection.project_summary(&mut state, link.clone()));
                assert!(!projection.project_summary(&mut state, link.clone()));
                assert_eq!(state.conversation.blocks.len(), 1);
                assert_eq!(state.subagent_views, [SubagentView::from(&link)]);

                if link.outcome == SubagentOutcome::Running {
                    link.outcome = SubagentOutcome::Finished {
                        result: "done".into(),
                        is_error: false,
                    };
                    assert!(projection.project_summary(&mut state, link.clone()));
                    assert_eq!(state.conversation.blocks.len(), 2);
                }
                assert!(!projection.project_summary(&mut state, link.clone()));
                assert_eq!(state.subagent_views[0].status, SubagentStatus::Success);
                assert!(
                    state
                        .conversation
                        .blocks
                        .iter()
                        .all(|block| block.local_notification)
                );
                assert!(
                    matches!(&state.conversation.blocks.last().unwrap().block.body,
                    phi_tui::BlockBody::Notify(notice) if notice.message.ends_with("finished"))
                );
            }
        }
    }

    #[test]
    fn interrupted_foreground_wait_keeps_inline_status() {
        let parent = crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (link, _) = child_fixture(&parent);
        let mut projection = SubagentProjection::default();
        let mut state = UiState::default();
        let tool = state
            .conversation
            .project_tool_call_started("agent-call", "Agent", "{}", None);
        projection.project_summary(&mut state, link.clone());
        assert_eq!(projection.runs[0].block, Some(tool));
        state.conversation.project_tool_call_finished(
            "agent-call",
            "agent tool call interrupted; subagent is still running",
            true,
            None,
        );
        assert!(!projection.project_summary(&mut state, link.clone()));
        assert_eq!(state.conversation.blocks.len(), 1);
        let call = &state.conversation.blocks[0].block;
        assert_eq!(call.status, BlockStatus::Error);
        assert_eq!(call.title_suffix[2].text(), " probe · running");

        let mut finished = link;
        finished.outcome = SubagentOutcome::Finished {
            result: "done".into(),
            is_error: false,
        };
        assert!(projection.project_summary(&mut state, finished));
        assert_eq!(state.conversation.blocks.len(), 1);
        let call = &state.conversation.blocks[0].block;
        assert_eq!(call.status, BlockStatus::Error);
        assert_eq!(call.title_suffix[2].text(), " probe · complete");
    }

    #[test]
    fn parent_cancel_distinguishes_pending_tool_from_launch_receipt() {
        for mode in ["foreground", "background"] {
            let parent =
                crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
            let (link, child) = child_fixture(&parent);
            let mut manager = SubagentProjection::default();
            let mut state = UiState::default();
            state.conversation.project_main_run_started();
            let tool = state.conversation.project_tool_call_started(
                "agent-call",
                "Agent",
                &serde_json::json!({"mode": mode}).to_string(),
                None,
            );
            assert!(manager.project_summary(&mut state, link.clone()));
            assert_eq!(state.conversation.blocks[0].id, tool);
            assert_eq!(
                state.conversation.blocks[0].block.status,
                BlockStatus::Running
            );
            if mode == "background" {
                assert!(state.conversation.project_tool_call_finished(
                    "agent-call",
                    "launch receipt",
                    false,
                    None,
                ));
            }

            state.project_run_cancelled();
            refresh_detail(&mut manager.runs[0], child.clone(), None).unwrap();
            manager.selected = Some(link.child_agent_id.clone());
            manager.switch_to_main();
            manager.project_summary(&mut state, link);

            assert_eq!(state.conversation.blocks[0].id, tool);
            assert_eq!(
                state.conversation.blocks[0].block.status,
                if mode == "background" {
                    BlockStatus::Success
                } else {
                    BlockStatus::Error
                }
            );
            assert_eq!(state.subagent_views[0].status, SubagentStatus::Running);
            assert!(manager.runs[0].is_working());
            assert!(manager.runs[0].detail.is_none());
            assert!(manager.active_subagent().is_none());
            if mode == "background" {
                let mut cancelled = manager.runs[0].link.clone();
                cancelled.outcome = SubagentOutcome::Cancelled;
                assert!(manager.project_summary(&mut state, cancelled));
                assert_eq!(state.subagent_views[0].status, SubagentStatus::Cancelled);
                assert_eq!(
                    state.conversation.blocks[0].block.status,
                    BlockStatus::Success
                );
            }
        }
    }

    #[test]
    fn admission_controls_projection() {
        let parent = crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (mut link, _) = child_fixture(&parent);
        link.admission = phi_sdk::agents::SubagentAdmission::Pending;
        let mut manager = SubagentProjection::default();
        let mut state = UiState::default();
        assert!(!manager.project_summary(&mut state, link.clone()));
        assert!(state.subagent_views.is_empty());

        link.admission = phi_sdk::agents::SubagentAdmission::Accepted;
        assert!(manager.project_summary(&mut state, link.clone()));
        assert_eq!(state.subagent_views[0].status, SubagentStatus::Running);
        link.admission = phi_sdk::agents::SubagentAdmission::Rejected;
        link.outcome = SubagentOutcome::Finished {
            result: "startup failed".into(),
            is_error: true,
        };
        let mut rejected = SubagentProjection::default();
        assert!(rejected.project_summary(&mut state, link));
        assert_eq!(state.subagent_views[0].status, SubagentStatus::Failed);
    }

    fn append_agent_call(parent: &mut Session) {
        parent.append_assistant_message(
            Default::default(),
            None,
            vec![ContentBlock::ToolCall {
                metadata: None,
                invalid_arguments: None,
                id: "agent-call".into(),
                name: "Agent".into(),
                args: serde_json::json!({"action": "create", "role": "probe"}),
                provider_call_id: None,
                provider_item_id: None,
            }],
            "local".into(),
            phi_sdk::providers::ProviderApi::OpenAiCompletions,
            "test".into(),
            Usage::default(),
            "tool_use".into(),
        );
    }

    fn append_child_activity(child: &mut Session) {
        child.append_assistant_message(
            Default::default(),
            Some(INITIAL_TURN_ID.into()),
            vec![
                ContentBlock::Thinking {
                    text: "private reasoning".into(),
                    metadata: None,
                },
                ContentBlock::Text {
                    metadata: None,
                    text: SharedText::new("private assistant body"),
                },
                ContentBlock::ToolCall {
                    metadata: None,
                    invalid_arguments: None,
                    id: "call".into(),
                    name: "Bash".into(),
                    args: serde_json::json!({"command": "ls -la"}),
                    provider_call_id: None,
                    provider_item_id: None,
                },
            ],
            "local".into(),
            phi_sdk::providers::ProviderApi::OpenAiCompletions,
            "test".into(),
            Usage::default(),
            "tool_use".into(),
        );
        child.append_entry(TranscriptEntryKind::Message {
            message: AgentMessage::ToolResult {
                tool_call_id: "call".into(),
                tool_name: "Bash".into(),
                provider_call_id: None,
                provider_item_id: None,
                content: vec![ContentBlock::Text {
                    metadata: None,
                    text: SharedText::new("private tool body"),
                }],
                is_error: false,
                details: None,
            },
        });
    }

    #[test]
    fn resumed_workflow_workers_restore_recorded_terminal_status() {
        use crate::session::storage::{WorkflowStorage, load_session, save_session, session_path};

        let root = std::path::PathBuf::from("/tmp")
            .join(format!("phi-worker-resume-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut parent =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        parent.working_dir = root.to_string_lossy().into();
        let (mut link, child) = child_fixture(&parent);
        link.child_agent_id = child.id.to_string();
        link.parent_tool_call_id = Some("workflow-call".into());
        parent.children.push((&link).try_into().unwrap());
        let run_id: phi_sdk::workflow::WorkflowRunId =
            uuid::Uuid::new_v4().to_string().parse().unwrap();
        parent.workflow_run_ids.push(run_id);
        parent.append_entry(TranscriptEntryKind::Message {
            message: AgentMessage::ToolResult {
                tool_call_id: "workflow-call".into(),
                tool_name: "Workflow".into(),
                provider_call_id: None,
                provider_item_id: None,
                content: vec![ContentBlock::Text {
                    metadata: None,
                    text: serde_json::json!({"run_id": run_id, "status": "accepted"})
                        .to_string()
                        .into(),
                }],
                is_error: false,
                details: None,
            },
        });
        save_session(&parent).unwrap();
        let storage = WorkflowStorage::new(&parent, run_id).unwrap();
        for (status, value, error, expected) in [
            (
                "succeeded",
                Some("private output"),
                None,
                SubagentStatus::Success,
            ),
            ("succeeded", Some(""), None, SubagentStatus::Success),
            (
                "failed",
                None,
                Some("worker failed"),
                SubagentStatus::Failed,
            ),
            (
                "cancelled",
                None,
                Some("stopped"),
                SubagentStatus::Cancelled,
            ),
            ("running", None, None, SubagentStatus::Interrupted),
            ("succeeded", None, None, SubagentStatus::Interrupted),
            (
                "succeeded",
                Some("output"),
                Some("error"),
                SubagentStatus::Interrupted,
            ),
        ] {
            storage
                .save(&serde_json::json!({
                    "version": 2, "creator_id": parent.id, "run_id": run_id, "name": "saved workflow",
                    "state": {"status": "settled", "execution_status": "completed", "cleanup_errors": [], "invocations": [{
                        "id": 0, "role": "probe", "prompt": "inspect",
                        "worker_instance_id": link.child_agent_id,
                        "worker_session": parent.children[0],
                        "status": status, "value": value, "error": error,
                    }]},
                }))
                .unwrap();
            let restored = load_session(session_path(&parent).to_str().unwrap()).unwrap();
            let mut state = UiState::default();
            let mut projection = SubagentProjection::default();
            projection.restore_summaries(&mut state, &restored);
            assert_eq!(state.subagent_views[0].status, expected, "{status}");
            assert!(!projection.project_summary(&mut state, (&restored.children[0]).into()));
            assert_eq!(state.subagent_views[0].status, expected);
            assert!(state.activity_agents.is_empty());
            assert!(!projection.runs[0].is_working());
            assert!(
                !serde_json::to_string(&restored.children)
                    .unwrap()
                    .contains("private output")
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn restored_workers_keep_call_order_before_parent_continuation() {
        let mut parent =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        parent.append_assistant_message(
            Default::default(),
            None,
            vec![ContentBlock::ToolCall {
                metadata: None,
                invalid_arguments: None,
                id: "workflow-call".into(),
                name: "Workflow".into(),
                args: serde_json::json!({}),
                provider_call_id: None,
                provider_item_id: None,
            }],
            "local".into(),
            phi_sdk::providers::ProviderApi::OpenAiCompletions,
            "test".into(),
            Usage::default(),
            "tool_use".into(),
        );
        parent.append_assistant_message(
            Default::default(),
            None,
            vec![ContentBlock::Text {
                metadata: None,
                text: "parent continuation".into(),
            }],
            "local".into(),
            phi_sdk::providers::ProviderApi::OpenAiCompletions,
            "test".into(),
            Usage::default(),
            "stop".into(),
        );
        for id in ["first-worker", "second-worker"] {
            let (mut link, _) = child_fixture(&parent);
            link.child_agent_id = id.into();
            link.parent_tool_call_id = Some("workflow-call".into());
            parent.children.push((&link).try_into().unwrap());
        }
        let mut state = UiState::default();
        state.rebuild_history(&parent);
        state.notify(NotifyKind::Info, "resumed session");
        let mut projection = SubagentProjection::default();
        projection.restore_summaries(&mut state, &parent);
        let blocks = &state.conversation.blocks;
        assert_eq!(blocks.len(), 5);
        assert_eq!(blocks[0].tool_call_id.as_deref(), Some("workflow-call"));
        assert_eq!(Some(blocks[1].id), projection.runs[0].block);
        assert_eq!(Some(blocks[2].id), projection.runs[1].block);
        assert!(
            matches!(&blocks[3].block.body, phi_tui::BlockBody::Text(text) if text == "parent continuation")
        );
        assert!(blocks[4].local_notification);
    }

    #[test]
    fn background_updates_and_recovery_preserve_notices() {
        let mut parent =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (mut link, _) = child_fixture(&parent);
        link.mode = Some(phi_sdk::agent_manager::DelegationMode::Background);
        parent.children.push((&link).try_into().unwrap());
        let mut projection = SubagentProjection::default();
        let mut state = UiState::default();
        projection.reset_for(&AgentInstanceId::new(parent.id.as_str()));
        projection.project_summary(&mut state, link.clone());
        let revision = state.conversation.projection_revision;
        link.alias = Some("renamed worker".into());
        assert!(!projection.project_summary(&mut state, link.clone()));
        assert_eq!(state.conversation.projection_revision, revision);
        assert_eq!(state.subagent_views, [SubagentView::from(&link)]);

        for outcome in [
            SubagentOutcome::Running,
            SubagentOutcome::Finished {
                result: "done".into(),
                is_error: false,
            },
        ] {
            link.outcome = outcome;
            projection.project_summary(&mut state, link.clone());
            let notice_ids: Vec<_> = state
                .conversation
                .blocks
                .iter()
                .map(|block| block.id)
                .collect();
            state.recover_history(&parent);
            projection.restore_summaries(&mut state, &parent);
            assert_eq!(projection.runs[0].link, link);
            assert_eq!(state.subagent_views, [SubagentView::from(&link)]);
            assert!(!projection.project_summary(&mut state, link.clone()));
            assert_eq!(
                state
                    .conversation
                    .blocks
                    .iter()
                    .map(|block| block.id)
                    .collect::<Vec<_>>(),
                notice_ids
            );
        }
        assert_eq!(state.conversation.blocks.len(), 2);

        let mut resumed = UiState::default();
        projection.restore_summaries(&mut resumed, &parent);
        assert!(resumed.conversation.blocks.is_empty());
        assert_eq!(resumed.subagent_views, [SubagentView::from(&link)]);
    }

    #[test]
    fn recovery_preserves_selected_child_observation_and_detail() {
        let mut parent =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (link, mut child) = child_fixture(&parent);
        append_child_activity(&mut child);
        parent.children.push((&link).try_into().unwrap());
        append_agent_call(&mut parent);
        let mut projection = SubagentProjection::default();
        let mut state = UiState::default();
        state.rebuild_history(&parent);
        projection.reset_for(&AgentInstanceId::new(parent.id.as_str()));
        projection.selected = Some(link.child_agent_id.clone());
        projection.project_view(
            &mut state,
            link.clone(),
            crate::runtime::SubagentView {
                link: link.clone(),
                session: child,
                compact_enabled: Some(true),
                live_run: None,
                generation_id: None,
            },
        );
        let original_block = projection.runs[0].block.unwrap();
        let detail_source = projection.runs[0]
            .detail
            .as_ref()
            .unwrap()
            .1
            .source()
            .clone();

        state.recover_history(&parent);
        projection.restore_summaries(&mut state, &parent);

        assert_eq!(projection.runs[0].link, link);
        assert_eq!(
            projection.active_subagent(),
            Some(link.child_agent_id.as_str())
        );
        assert_eq!(projection.runs[0].compact_enabled, Some(true));
        assert_eq!(
            projection.runs[0].detail.as_ref().unwrap().1.source(),
            &detail_source
        );
        assert_ne!(projection.runs[0].block, Some(original_block));
        assert_eq!(state.subagent_views, [SubagentView::from(&link)]);
        assert!(!projection.project_summary(&mut state, link));
        assert!(
            state
                .conversation
                .blocks
                .iter()
                .all(|block| !block.local_notification)
        );
    }

    #[test]
    fn changing_parent_resets_child_observations() {
        let parent = crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (mut link, _) = child_fixture(&parent);
        link.mode = Some(phi_sdk::agent_manager::DelegationMode::Background);
        let mut projection = SubagentProjection::default();
        let mut state = UiState::default();
        projection.reset_for(&AgentInstanceId::new(parent.id.as_str()));
        projection.project_summary(&mut state, link.clone());
        projection.selected = Some(link.child_agent_id.clone());

        let mut replacement =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        link.outcome = SubagentOutcome::Finished {
            result: "done".into(),
            is_error: false,
        };
        replacement.children.push((&link).try_into().unwrap());
        state.rebuild_history(&replacement);
        projection.restore_summaries(&mut state, &replacement);

        assert_eq!(projection.active_subagent(), None);
        assert_eq!(projection.runs.len(), 1);
        assert_eq!(
            projection.runs[0].link,
            SubagentChildLink::from(&replacement.children[0])
        );
        assert!(
            state
                .conversation
                .blocks
                .iter()
                .all(|block| !block.local_notification)
        );
    }

    #[test]
    fn history_round_trip_preserves_delegation_presentation() {
        use phi_sdk::agent_manager::DelegationMode;

        for mode in [DelegationMode::Foreground, DelegationMode::Background] {
            let mut parent =
                crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
            let (mut link, _) = child_fixture(&parent);
            link.mode = Some(mode);
            parent.children.push((&link).try_into().unwrap());
            append_agent_call(&mut parent);
            let saved = serde_json::to_value(&parent).unwrap();
            let restored: Session = serde_json::from_value(saved).unwrap();
            let mut projection = SubagentProjection::default();
            let mut state = UiState::default();
            state.rebuild_history(&restored);
            projection.restore_summaries(&mut state, &restored);

            assert_eq!(state.subagent_views[0].mode, Some(mode));
            let blocks = &state.conversation.blocks;
            assert_eq!(blocks.len(), 1);
            assert_eq!(
                blocks[0].block.title_suffix.is_empty(),
                mode == DelegationMode::Background
            );
            projection.restore_summaries(&mut state, &restored);
            assert_eq!(projection.runs.len(), 1);
        }
    }

    #[test]
    fn restored_foreground_status_waits_for_matching_call() {
        let mut parent =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (link, _) = child_fixture(&parent);
        let mut saved = link.clone();
        saved.parent_tool_call_id = None;
        parent.children.push((&saved).try_into().unwrap());
        let mut state = UiState::default();
        state.notify(NotifyKind::Info, "resumed session");
        let mut projection = SubagentProjection::default();
        for _ in 0..2 {
            projection.restore_summaries(&mut state, &parent);
        }
        assert_eq!(state.subagent_views[0].id, link.child_agent_id);
        assert_eq!(state.conversation.blocks.len(), 1);
        assert!(!projection.project_summary(&mut state, link.clone()));

        let tool =
            state
                .conversation
                .project_tool_call_started("agent-call", "Codemode", "{}", None);
        state.notify(NotifyKind::Info, "later notice");
        assert!(projection.project_summary(&mut state, link.clone()));
        assert!(!projection.project_summary(&mut state, link));
        let [notice, call, row, later_notice] = state.conversation.blocks.as_slice() else {
            panic!("expected the status row between the call and later notice");
        };
        assert!(later_notice.local_notification);
        assert!(notice.local_notification);
        assert_eq!(call.id, tool);
        assert!(call.block.title_suffix.is_empty());
        assert_eq!(row.block.title, "[agent] probe");
        assert_eq!(row.block.title_suffix[0].text(), " · running");
        assert!(!row.block.is_collapsible());
    }

    #[test]
    fn canonical_reads_preserve_call_identity_and_reattach_without_consuming_history() {
        let mut parent =
            crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        append_agent_call(&mut parent);
        let (mut link, mut child) = child_fixture(&parent);
        append_child_activity(&mut child);
        let before = serde_json::to_string(&child).unwrap();
        let mut state = UiState::default();
        state.editor.replace_text("retained editor");
        let mut first = SubagentProjection::default();
        let original_block =
            state
                .conversation
                .project_tool_call_started("agent-call", "Agent", "{}", None);
        assert!(first.project_summary(&mut state, link.clone()));
        assert_eq!(state.subagent_views[0].status, SubagentStatus::Running);
        assert_eq!(
            state.conversation.blocks[0].block.status,
            BlockStatus::Running
        );
        assert_eq!(
            state.conversation.blocks[0].block.title_suffix[2].text(),
            " probe · running"
        );
        parent.append_entry(TranscriptEntryKind::Message {
            message: AgentMessage::ToolResult {
                tool_call_id: "agent-call".into(),
                tool_name: "Agent".into(),
                provider_call_id: None,
                provider_item_id: None,
                content: vec![ContentBlock::Text {
                    metadata: None,
                    text: SharedText::new(r#"{"agentId":"child"}"#),
                }],
                is_error: false,
                details: None,
            },
        });
        assert!(!first.project_summary(&mut state, link.clone()));
        link.alias = Some("security".into());
        assert!(first.project_summary(&mut state, link.clone()));
        assert_eq!(
            state.conversation.blocks[0].block.title_suffix[2].text(),
            " security (probe) · running"
        );
        assert_eq!(state.subagent_views[0].alias.as_deref(), Some("security"));
        assert!(first.runs[0].detail.is_none());
        assert_eq!(first.runs[0].block, Some(original_block));
        assert_eq!(state.conversation.blocks.len(), 1);
        state.conversation.project_tool_result(
            original_block,
            r#"{"agentId":"child"}"#,
            false,
            None,
        );
        assert_eq!(
            state.conversation.blocks[0].block.status,
            BlockStatus::Success
        );
        assert_eq!(
            state.conversation.blocks[0].block.title_suffix[2].text(),
            " security (probe) · running"
        );
        assert!(
            state.conversation.blocks[0]
                .block
                .title
                .starts_with("Agent")
        );
        refresh_detail(&mut first.runs[0], child.clone(), None).unwrap();
        first.selected = Some(link.child_agent_id.clone());
        let detail = &first.runs[0].detail.as_ref().unwrap().1;
        assert!(detail.blocks.iter().any(|block| matches!(&block.block.body,
                phi_tui::BlockBody::Output(text) if text.contains("private tool body"))));
        assert!(detail.blocks.iter().any(|block| matches!(&block.block.body,
                phi_tui::BlockBody::Text(text) if text.contains("private assistant body"))));
        state.conversation.toggle_all_collapsible_blocks();
        link.outcome = SubagentOutcome::Finished {
            result: "private outcome".into(),
            is_error: false,
        };
        assert!(first.project_summary(&mut state, link.clone()));
        assert_eq!(first.active_subagent(), Some("child"));
        assert_eq!(
            state.conversation.blocks[0].block.title_suffix[2].text(),
            " security (probe) · complete"
        );
        assert_eq!(state.subagent_views[0].status, SubagentStatus::Success);
        assert_eq!(state.editor.text(), "retained editor");
        first.switch_to_main();
        assert!(first.runs[0].detail.is_none());
        parent.append_assistant_message(
            Default::default(),
            None,
            vec![ContentBlock::Text {
                metadata: None,
                text: "parent continuation".into(),
            }],
            "local".into(),
            phi_sdk::providers::ProviderApi::OpenAiCompletions,
            "test".into(),
            Usage::default(),
            "stop".into(),
        );
        let mut reattached = SubagentProjection::default();
        let mut reattached_state = UiState::default();
        reattached_state.rebuild_history(&parent);
        let replayed_tool = reattached_state.conversation.blocks[0].id;
        let continuation = reattached_state.conversation.blocks[1].id;
        parent.children.push((&link).try_into().unwrap());
        reattached.restore_summaries(&mut reattached_state, &parent);
        assert_eq!(reattached.runs[0].link.display_name(), "security (probe)");
        assert_eq!(reattached_state.conversation.blocks.len(), 2);
        reattached.selected = Some("child".into());
        assert!(reattached.project_summary(&mut reattached_state, link));
        assert_eq!(reattached.runs.len(), 1);
        assert_eq!(reattached_state.subagent_views.len(), 1);
        assert_eq!(reattached_state.subagent_views[0].id, "child");
        assert_eq!(reattached.active_subagent(), Some("child"));
        assert_eq!(reattached_state.conversation.blocks.len(), 2);
        assert_eq!(reattached_state.conversation.blocks[0].id, replayed_tool);
        assert_eq!(
            reattached_state.conversation.blocks[0]
                .tool_call_id
                .as_deref(),
            Some("agent-call")
        );
        assert_eq!(Some(replayed_tool), reattached.runs[0].block);
        assert_eq!(reattached_state.conversation.blocks[1].id, continuation);
        assert_eq!(
            state
                .conversation
                .blocks
                .iter()
                .filter(|block| block.agent_container || block.parent_id.is_some())
                .count(),
            0
        );
        assert_eq!(before, serde_json::to_string(&child).unwrap());
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum PermissionPhase {
        InitialForeground,
        InitialBackground,
        CancelledForeground,
        RetainedFollowup,
    }

    #[tokio::test]
    async fn foreground_child_is_visible_before_tool_result() {
        verify_live_child_permission(PermissionPhase::InitialForeground).await;
    }

    #[tokio::test]
    async fn background_child_keeps_permissions_without_summary() {
        verify_live_child_permission(PermissionPhase::InitialBackground).await;
    }

    #[tokio::test]
    async fn foreground_child_cancel_returns_tool_failure() {
        verify_live_child_permission(PermissionPhase::CancelledForeground).await;
    }

    #[tokio::test]
    async fn late_poll_finds_retained_permission() {
        verify_live_child_permission(PermissionPhase::RetainedFollowup).await;
    }

    async fn verify_live_child_permission(phase: PermissionPhase) {
        use crate::cli::Cli;
        use crate::config::Settings;
        use crate::runtime::preparation::tests::TestConfiguration;
        use crate::runtime::session::SessionActivation;
        use crate::runtime::{AgentRuntimeAssembler, RuntimeResources, TestRuntime};
        use clap::Parser;
        use phi_sdk::agent_manager::DelegationMode;
        use serde_json::{Value, json};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root =
            std::path::Path::new("/tmp").join(format!("phi-retained-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".phi/agents")).unwrap();
        std::fs::write(
            root.join(".phi/agents/probe.md"),
            "---\nname: probe\ndescription: probe\nmodel: child\ntools: [Bash]\n---\nReview work.",
        )
        .unwrap();
        std::fs::write(
            root.join(".phi/settings.json"),
            json!({
                "defaultProvider":"local", "defaultModel":"test", "defaultTools":["+Agent"], "memory":{"enabled":false},
                "sandbox":{"enabled":false}, "permission":{"bash":"ask","tools":{"agent":"allow"}},
                "extensions":["!*.lua"]
            })
            .to_string(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mode = if phase == PermissionPhase::InitialBackground {
            DelegationMode::Background
        } else {
            DelegationMode::Foreground
        };
        let server = tokio::spawn(async move {
            let mut child_requests = 0;
            loop {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let request: Value = loop {
                    let mut buffer = [0; 4096];
                    let count = connection.read(&mut buffer).await.unwrap();
                    assert_ne!(count, 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(start) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..start]).to_lowercase();
                        let length: usize = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .unwrap()
                            .parse()
                            .unwrap();
                        if bytes.len() >= start + 4 + length {
                            break serde_json::from_slice(&bytes[start + 4..start + 4 + length])
                                .unwrap();
                        }
                    }
                };
                let (delta, reason) = if request["model"] == "child" {
                    child_requests += 1;
                    if child_requests == 1 && phase == PermissionPhase::RetainedFollowup {
                        (json!({"content":"initial work finished"}), "stop")
                    } else {
                        (
                            json!({"tool_calls":[{"index":0,"id":"ask-bash","type":"function","function":{"name":"Bash","arguments":"{\"command\":\"printf retained-worker\"}"}}]}),
                            "tool_calls",
                        )
                    }
                } else if phase != PermissionPhase::RetainedFollowup
                    && !request["messages"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|message| message["role"] == "tool")
                {
                    (
                        json!({"tool_calls":[{"index":0,"id":"agent-call","type":"function","function":{"name":"Agent","arguments":json!({"action":"create","role":"probe","mode":mode,"prompt":"first work"}).to_string()}}]}),
                        "tool_calls",
                    )
                } else {
                    (json!({"content":"parent summary"}), "stop")
                };
                let chunk = json!({"id":"completion","model":request["model"],"choices":[{"delta":delta,"finish_reason":reason}]});
                let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = connection.write_all(response.as_bytes()).await;
            }
        });
        std::fs::write(root.join("models.json"), json!({"providers":{"local":{"api":"openai-completions","baseUrl":format!("http://{address}/v1"),"models":{"test":{"contextWindow":128000},"child":{"contextWindow":128000}}}}}).to_string()).unwrap();
        let catalog = Arc::new(
            phi_sdk::models::ModelCatalog::load(phi_sdk::models::ModelCatalogOptions {
                store_path: root.join("store.json"),
                user_paths: vec![root.join("models.json")],
                offline: true,
            })
            .unwrap(),
        );
        let cli = Arc::new(Cli::parse_from(["phi"]));
        let mut config = Settings::default();
        config.default_provider = Some("local".into());
        config.default_model = Some("test".into());
        config.default_thinking_level = Some("low".into());
        config.default_tools = Some(vec!["+Agent".into()]);
        config.memory = Some(serde_json::from_value(json!({"enabled":false})).unwrap());
        config.permission = Some(json!({"bash":"ask","tools":{"agent":"allow"}}));
        let resources = RuntimeResources::new_for(
            phi_sdk::PhiRuntimeServices::new()
                .model_catalog(catalog.clone())
                .permission_policy(
                    phi_sdk::permission::PermissionConfig {
                        mode: phi_sdk::permission::PermissionMode::Allow,
                        ..Default::default()
                    },
                    Some(root.clone()),
                )
                .interactive(true),
            Arc::new(phi_sdk::extension::ExtensionRuntime::load()),
            catalog.clone(),
            phi_sdk::sandbox::Sandbox::new(false, root.clone()).unwrap(),
            &root,
        );
        let runtime = Arc::new(TestRuntime::new(AgentRuntimeAssembler::new(resources)));
        runtime.preparation.enable_subagents(&runtime.sessions);
        TestConfiguration::new(cli, config, Default::default(), Vec::new(), catalog)
            .install(&runtime.preparation);
        let mut session =
            crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
        session.working_dir = root.to_string_lossy().into();
        let parent = SessionActivation::new(runtime.sessions.clone(), runtime.preparation.clone())
            .unwrap()
            .start_session(session, phase == PermissionPhase::CancelledForeground)
            .await
            .unwrap();
        let creation = if phase != PermissionPhase::RetainedFollowup {
            parent
                .instance()
                .submit_directed(
                    phi_sdk::turn::TurnPrompt {
                        prompt: if mode == DelegationMode::Background {
                            "@probe -b first work"
                        } else {
                            "@probe -f first work"
                        }
                        .into(),
                        source: phi_sdk::lifecycle::UserPromptSubmitSource::Interactive,
                        tool_policy: Default::default(),
                        injected_context: Vec::new(),
                        images: Vec::new(),
                    },
                    phi_sdk::turn::DirectedDelegation {
                        agent: "probe".into(),
                        mode: Some(mode),
                    },
                )
                .await
                .unwrap();
            let admission = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(snapshot) = parent
                        .instance()
                        .subagent_snapshots()
                        .await
                        .unwrap()
                        .into_iter()
                        .find(|snapshot| {
                            snapshot.status.admission
                                == phi_sdk::agents::SubagentAdmission::Accepted
                        })
                    {
                        assert!(snapshot.status.outcome.is_none());
                        break snapshot.status.creation;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(
                admission.is_ok(),
                "child was not admitted: {:?}",
                parent.instance().snapshot()
            );
            admission.unwrap()
        } else {
            let creation = parent
                .instance()
                .spawn_subagent(phi_sdk::agent_manager::AgentSpawnRequest::new(
                    "probe",
                    "first work",
                ))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !parent
                    .instance()
                    .subagent_status(creation.instance_id().clone())
                    .await
                    .unwrap()
                    .is_some_and(|status| status.outcome.is_some())
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            runtime
                .manager
                .for_agent(parent.instance().id())
                .unwrap()
                .send_message(creation.instance_id(), "followup")
                .await
                .unwrap();
            creation
        };
        assert_eq!(parent.session().await.children[0].mode, creation.mode());
        let child = runtime.sessions.get(creation.instance_id()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while child.instance().snapshot().pending_interactions.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let attachment = AgentAttachment::new(
            &parent,
            runtime.sessions.session_access(parent.instance().id()),
            runtime.preparation.clone(),
        );
        let mut parent_view = parent.session().await;
        parent_view.set_transcript(attachment.transcript().await.unwrap());
        let mut projection = SubagentProjection::default();
        let mut state = UiState::default();
        state.features.activities = true;
        state.rebuild_history(&parent_view);
        let foreground = matches!(
            phase,
            PermissionPhase::InitialForeground | PermissionPhase::CancelledForeground
        );
        if foreground {
            let links = attachment.subagents().await.unwrap();
            let link = links
                .iter()
                .find(|link| link.child_agent_id == creation.instance_id().as_str())
                .unwrap();
            assert_eq!(link.admission, phi_sdk::agents::SubagentAdmission::Accepted);
            assert_eq!(link.outcome, SubagentOutcome::Running);
            assert!(parent_view.current_branch().iter().all(|entry| !matches!(
                &entry.kind,
                TranscriptEntryKind::Message { message: AgentMessage::ToolResult { tool_call_id, .. } }
                    if tool_call_id.as_str() == "agent-call"
            )));
        }
        assert!(
            futures_util::FutureExt::now_or_never(projection.poll(&attachment, &mut state))
                .expect("child reads must not suspend the UI turn")
                .is_ok()
        );
        projection.settle(&attachment, &mut state).await.unwrap();
        if phase == PermissionPhase::InitialBackground {
            let link = attachment
                .subagents()
                .await
                .unwrap()
                .into_iter()
                .find(|link| link.child_agent_id == creation.instance_id().as_str())
                .unwrap();
            assert_eq!(link.outcome, SubagentOutcome::Running);
            assert!(projection.runs[0].block.is_none());
            assert!(projection.runs[0].detail.is_none());
            assert!(
                state
                    .conversation
                    .blocks
                    .iter()
                    .all(|block| !block.agent_container && block.parent_id.is_none())
            );
            assert!(state.conversation.blocks.iter().any(|block| matches!(&block.block.body, phi_tui::BlockBody::Notify(notice) if notice.message.ends_with("running in background"))));
            let mut stale_view = attachment
                .subagent_view(&link.child_agent_id)
                .await
                .unwrap();
            stale_view.compact_enabled = Some(!stale_view.compact_enabled.unwrap_or(false));
            let stale_link = link.clone();
            let child = attachment
                .child_attachment(&link.child_agent_id)
                .await
                .unwrap();
            let stale_read = tokio::spawn(async move {
                Ok(ChildRead {
                    links: vec![stale_link.clone()],
                    attachments: vec![child],
                    detail: Some((stale_link.child_agent_id, Ok(stale_view))),
                })
            });
            while !stale_read.is_finished() {
                tokio::task::yield_now().await;
            }
            projection.pending = Some(stale_read);
            assert!(
                projection
                    .open(link.child_agent_id.clone(), &attachment, &mut state)
                    .await
                    .unwrap()
            );
            let compact_enabled = projection.runs[0].compact_enabled;
            projection.poll(&attachment, &mut state).await.unwrap();
            assert_eq!(
                projection.runs[0].compact_enabled, compact_enabled,
                "an older passive read must not overwrite a freshly opened view"
            );
            assert!(projection.runs[0].detail.is_some());
            assert!(projection.runs[0].block.is_none());
            projection.switch_to_main();
            assert!(projection.runs[0].detail.is_none());
        }
        if foreground {
            assert_eq!(
                state.subagent_views.len(),
                1,
                "SDK and application expose the running child, but UI omitted it"
            );
            assert_eq!(state.subagent_views[0].status, SubagentStatus::Running);
            let tool = state
                .conversation
                .blocks
                .iter()
                .find(|block| block.tool_call_id.as_deref() == Some("agent-call"))
                .unwrap();
            assert_eq!(tool.block.status, BlockStatus::Running);
            crate::interactive::select_subagent_view(
                &attachment,
                &mut state,
                creation.instance_id().as_str(),
            )
            .await;
            assert!(
                projection
                    .open(
                        creation.instance_id().as_str().into(),
                        &attachment,
                        &mut state
                    )
                    .await
                    .unwrap()
            );
            assert_eq!(
                projection.active_subagent(),
                Some(creation.instance_id().as_str())
            );
        }
        if phase == PermissionPhase::InitialForeground {
            state.active_thinking_level = Some("high".into());
            let frame = crate::interactive::render::build_ui_frame(
                &mut projection.render_target(&mut state, &parent_view),
                phi_tui::RenderArea {
                    width: 100,
                    height: Some(24),
                },
                &phi_tui::Theme::default(),
            )
            .frame;
            assert!(
                frame.lines.iter().any(|line| line.text.contains(" • low")),
                "{:?}",
                frame
                    .lines
                    .iter()
                    .map(|line| &line.text)
                    .collect::<Vec<_>>()
            );
            assert!(!frame.lines.iter().any(|line| line.text.contains("• high")));
        }
        let (_, interactions) = projection
            .interaction_owner(&attachment, None)
            .await
            .unwrap();
        assert!(
            !interactions.is_empty(),
            "initial completion hid a live child permission"
        );
        if foreground {
            state.conversation.restore_live_run(&attachment.snapshot());
            let mut events = attachment.subscribe();
            if phase == PermissionPhase::InitialForeground {
                attachment.abort().await.unwrap();
            } else {
                projection
                    .cancel(creation.instance_id().as_str(), &attachment)
                    .await
                    .unwrap();
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    super::super::drain_agent_events(
                        &attachment,
                        &mut events,
                        &mut state,
                        &mut parent_view,
                    )
                    .await;
                    if !state.conversation.run_active_projection() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let tool = state
                .conversation
                .blocks
                .iter()
                .find(|block| block.tool_call_id.as_deref() == Some("agent-call"))
                .unwrap();
            assert_eq!(tool.block.status, BlockStatus::Error);
            let phi_tui::BlockBody::Output(text) = &tool.block.body else {
                panic!("expected Agent tool output");
            };
            if phase == PermissionPhase::InitialForeground {
                assert!(text.starts_with("agent tool call interrupted; subagent is still running"));
            } else {
                let result: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(result["instance_id"], creation.instance_id().as_str());
                assert_eq!(result["mode"], "foreground");
                assert_eq!(
                    result["outcome"],
                    serde_json::json!({
                        "cancelled": {"reason": "user_requested"}
                    })
                );
            }
            parent_view.set_transcript(attachment.transcript().await.unwrap());
            let mut resumed = UiState::default();
            resumed.rebuild_history(&parent_view);
            let restored = resumed
                .conversation
                .blocks
                .iter()
                .find(|block| block.tool_call_id.as_deref() == Some("agent-call"))
                .unwrap();
            assert_eq!(restored.block.status, tool.block.status);
            assert!(matches!((&restored.block.body, &tool.block.body),
                (phi_tui::BlockBody::Output(restored), phi_tui::BlockBody::Output(live))
                    if **restored == **live));
            let tool_id = tool.id;
            projection.settle(&attachment, &mut state).await.unwrap();
            if phase == PermissionPhase::InitialForeground {
                assert_eq!(state.subagent_views[0].status, SubagentStatus::Running);
                assert!(!child.instance().snapshot().pending_interactions.is_empty());
                assert_eq!(projection.runs[0].block, Some(tool_id));
                let tool = &state.conversation.blocks[state.conversation.block_positions[&tool_id]];
                assert_eq!(tool.block.status, BlockStatus::Error);
                assert_eq!(tool.block.title_suffix[2].text(), " probe · running");
            } else {
                assert_eq!(state.subagent_views[0].status, SubagentStatus::Cancelled);
                let container = projection.runs[0].block.unwrap();
                assert_eq!(
                    state
                        .conversation
                        .blocks
                        .iter()
                        .find(|block| block.id == container)
                        .unwrap()
                        .block
                        .status,
                    BlockStatus::Error
                );
                let child_id = creation.instance_id();
                let has_child_tools = |state: &UiState| {
                    state
                        .conversation
                        .blocks
                        .iter()
                        .any(|block| block.tool_call_id.as_deref() == Some("ask-bash"))
                };
                assert!(!has_child_tools(&state));
                assert!(
                    projection.runs[0]
                        .detail
                        .as_ref()
                        .unwrap()
                        .1
                        .blocks
                        .iter()
                        .any(|block| {
                            block.tool_call_id.as_deref() == Some("ask-bash")
                                && block.block.input.as_deref() == Some("[printf retained-worker]")
                        })
                );
                state.conversation.toggle_all_collapsible_blocks();
                projection.settle(&attachment, &mut state).await.unwrap();
                assert!(!has_child_tools(&state));
                let detail_source = projection.runs[0]
                    .detail
                    .as_ref()
                    .unwrap()
                    .1
                    .source()
                    .clone();
                let saved = runtime
                    .sessions
                    .stop(child_id, phi_sdk::lifecycle::SessionEndReason::Quit)
                    .await
                    .unwrap();
                let archive = crate::session::storage::session_path(&saved);
                let withheld = archive.with_extension("held");
                std::fs::rename(&archive, &withheld).unwrap();
                projection.settle(&attachment, &mut state).await.unwrap();
                assert!(!has_child_tools(&state));

                std::fs::rename(&withheld, &archive).unwrap();
                tokio::time::sleep(SOURCE_RETRY_DELAY).await;
                projection.settle(&attachment, &mut state).await.unwrap();
                let expected = "[printf retained-worker]";
                assert!(!has_child_tools(&state));
                let detail = &projection.runs[0].detail.as_ref().unwrap().1;
                assert_eq!(detail.source(), &detail_source);
                assert!(detail.blocks.iter().any(|block| {
                    block.tool_call_id.as_deref() == Some("ask-bash")
                        && block.block.input.as_deref() == Some(expected)
                }));
            }
        }
        runtime
            .sessions
            .shutdown(phi_sdk::lifecycle::SessionEndReason::Quit)
            .await
            .unwrap();
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_selected_view_advances_timing_without_hidden_ticks() {
        let parent = crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (link, child) = child_fixture(&parent);
        let mut manager = SubagentProjection::default();
        let mut state = UiState::default();
        let main = state.conversation.project_tool_call_started(
            "main",
            "Bash",
            "{}",
            phi_sdk::tools::ToolDisplay::default(),
        );
        state
            .conversation
            .project_tool_execution_timing("main", chrono::Utc::now(), None);
        let position = state.conversation.block_positions[&main];
        let initial = state.conversation.blocks[position].block.footer.clone();
        assert!(initial.is_some());
        manager.project_summary(&mut state, link.clone());
        manager.selected = Some(link.child_agent_id);
        refresh_detail(&mut manager.runs[0], child, None).unwrap();
        let detail = &mut manager.runs[0].detail.as_mut().unwrap().1;
        detail.project_tool_call_started("child", "Bash", "{}", None);
        detail.project_tool_execution_timing("child", chrono::Utc::now(), None);
        let observed = Instant::now() + Duration::from_secs(2);
        assert!(manager.advance_clocks(&mut state, observed));
        assert_eq!(state.conversation.blocks[position].block.footer, initial);
        assert!(!manager.advance_clocks(&mut state, observed));
        manager.switch_to_main();
        assert!(manager.advance_clocks(&mut state, observed));
        assert_ne!(state.conversation.blocks[position].block.footer, initial);
    }

    #[test]
    fn failed_detail_refresh_retains_view_and_sets_retry() {
        let parent = crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (link, mut child) = child_fixture(&parent);
        let mut manager = SubagentProjection::default();
        let mut state = UiState::default();
        manager.project_summary(&mut state, link.clone());
        manager.selected = Some(link.child_agent_id.clone());
        child.append_user_message("retained");
        refresh_detail(&mut manager.runs[0], child.clone(), None).unwrap();
        let detail = &manager.runs[0].detail.as_ref().unwrap().1;
        let source = detail.source().clone();
        let id = detail.blocks[0].id;
        let leaf = child.leaf_id.clone();
        child.leaf_id = Some("missing".into());
        assert!(refresh_detail(&mut manager.runs[0], child.clone(), None).is_err());
        assert!(manager.runs[0].detail_pending);
        let detail = &manager.runs[0].detail.as_ref().unwrap().1;
        assert_eq!(detail.source(), &source);
        assert_eq!(detail.blocks[0].id, id);
        child.leaf_id = leaf;
        assert!(!refresh_detail(&mut manager.runs[0], child.clone(), None).unwrap());
        assert!(!manager.runs[0].detail_pending);
        child.append_user_message("retry");
        assert!(refresh_detail(&mut manager.runs[0], child, None).unwrap());
        let (session, detail) = manager.runs[0].detail.as_ref().unwrap();
        assert_eq!(detail.source(), &source);
        assert_eq!(detail.blocks[0].id, id);
        assert_eq!(detail.blocks.len(), 2);
        assert!(session.entries.is_empty());
    }

    #[test]
    fn selected_child_metadata_changes_invalidate_footer_without_rebuilding_history() {
        let updates: [fn(&mut Session); 5] = [
            |session| session.name.push_str(" renamed"),
            |session| session.provider = "updated-provider".into(),
            |session| session.model = "updated-model".into(),
            |session| session.context_window += 1,
            |session| session.total_estimated_tokens += 1,
        ];
        for update in updates {
            let parent =
                crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
            let (link, mut child) = child_fixture(&parent);
            let mut state = UiState::default();
            let mut run = SubagentRun::new(&mut state, link);
            refresh_detail(&mut run, child.clone(), None).unwrap();
            let revision = run.detail.as_ref().unwrap().1.projection_revision;

            update(&mut child);

            assert!(refresh_detail(&mut run, child.clone(), None).unwrap());
            assert_eq!(run.detail.as_ref().unwrap().1.projection_revision, revision);
            assert!(!refresh_detail(&mut run, child, None).unwrap());
        }
    }

    #[test]
    fn child_refresh_and_return_preserve_parent_draft_and_retained_window() {
        let parent = crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (link, mut child) = child_fixture(&parent);
        let mut manager = SubagentProjection::default();
        let mut state = UiState::default();
        state.editor.set_text("parent draft");
        state.conversation.blocks_expanded = Some(false);
        let parent_block =
            state
                .conversation
                .project_tool_call_started("agent-call", "Agent", "{}", None);
        manager.project_summary(&mut state, link.clone());
        state.conversation.buffer_initialized = true;
        state.conversation.buffer_first_block = Some(parent_block);
        state.conversation.painted_history_revision = 12;
        manager.selected = Some(link.child_agent_id);
        refresh_detail(&mut manager.runs[0], child.clone(), None).unwrap();
        let detail = &mut manager.runs[0].detail.as_mut().unwrap().1;
        detail.blocks_expanded = Some(true);
        detail.buffer_initialized = true;
        detail.painted_history_revision = 9;
        let source = detail.source().clone();
        append_child_activity(&mut child);
        refresh_detail(&mut manager.runs[0], child, None).unwrap();
        let (session, detail) = manager.runs[0].detail.as_ref().unwrap();
        assert!(session.entries.is_empty());
        assert!(!detail.blocks.is_empty());
        assert_eq!(detail.blocks_expanded, Some(true));
        assert!(detail.buffer_initialized);
        assert_eq!(detail.painted_history_revision, 9);
        assert_eq!(detail.source(), &source);
        manager.switch_to_main();
        assert!(manager.runs[0].detail.is_none());
        assert_eq!(state.editor.text(), "parent draft");
        assert_eq!(state.conversation.blocks_expanded, Some(false));
        assert_eq!(state.conversation.buffer_first_block, Some(parent_block));
        assert_eq!(state.conversation.painted_history_revision, 12);
        assert_eq!(state.conversation.blocks[0].id, parent_block);
    }

    #[tokio::test]
    async fn selected_child_recovers_live_and_completed_details_without_leaking_parent_payloads() {
        let parent = crate::session::new("local", "test", 1_000, &std::env::current_dir().unwrap());
        let (mut link, mut child) = child_fixture(&parent);
        let mut manager = SubagentProjection::default();
        let mut state = UiState::default();
        let mut live = phi_sdk::agent_instance::LiveRunSnapshot {
            assistant_text: "partial private assistant".into(),
            reasoning_text: "partial private reasoning".into(),
            ..Default::default()
        };
        let view = |live| crate::runtime::SubagentView {
            link: link.clone(),
            session: child.clone(),
            compact_enabled: Some(false),
            live_run: Some(live),
            generation_id: None,
        };
        assert!(manager.project_view(&mut state, link.clone(), view(live.clone())));
        assert!(manager.runs[0].detail.is_none());
        assert!(state.conversation.blocks.is_empty());
        assert!(!manager.project_view(&mut state, link.clone(), view(live.clone())));
        manager.selected = Some(link.child_agent_id.clone());
        assert!(manager.project_view(&mut state, link.clone(), view(live.clone())));
        assert!(!manager.project_view(&mut state, link.clone(), view(live.clone())));
        assert_eq!(manager.runs[0].compact_enabled, Some(false));
        let mut refreshed = view(live.clone());
        refreshed.compact_enabled = Some(true);
        assert!(manager.project_view(&mut state, link.clone(), refreshed));
        assert_eq!(manager.runs[0].compact_enabled, Some(true));
        let detail = &manager.runs[0].detail.as_ref().unwrap().1;
        assert!(detail.run_active_projection());
        assert!(detail.blocks.iter().any(|block| matches!(&block.block.body,
                phi_tui::BlockBody::Text(text) if text.contains("partial private assistant"))));
        assert!(detail.blocks.iter().any(|block| matches!(&block.block.body,
                phi_tui::BlockBody::Thinking(text) if text.contains("partial private reasoning"))));
        live.assistant_text.push_str(" continued");
        assert!(manager.project_view(&mut state, link.clone(), view(live.clone())));
        live.reasoning_text.clear();
        live.tool = Some(phi_sdk::agent_instance::LiveToolSnapshot {
            id: "live-call".into(),
            name: "Bash".into(),
            args: serde_json::json!({"command": "ls -la"}),
            display: None,
            started_at: None,
        });
        assert!(manager.project_view(&mut state, link.clone(), view(live)));
        assert!(state.conversation.blocks.is_empty());
        append_child_activity(&mut child);
        link.outcome = SubagentOutcome::Finished {
            result: "done".into(),
            is_error: false,
        };
        manager.project_summary(&mut state, link.clone());
        manager.project_view(
            &mut state,
            link.clone(),
            crate::runtime::SubagentView {
                link: link.clone(),
                session: child,
                compact_enabled: None,
                live_run: None,
                generation_id: None,
            },
        );
        assert!(manager.runs[0].compact_enabled.is_none());
        let detail = &manager.runs[0].detail.as_ref().unwrap().1;
        assert!(!detail.run_active_projection());
        assert!(detail.blocks.iter().any(|block| matches!(&block.block.body,
                phi_tui::BlockBody::Output(text) if text.contains("private tool body"))));
        manager.switch_to_main();
        assert!(manager.runs[0].detail.is_none());
    }
}

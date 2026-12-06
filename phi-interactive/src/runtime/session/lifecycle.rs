//! Runtime commits and application Session associations/persistence.
//! SDK membership remains owned by AgentManager.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock, Weak};

use phi_sdk::PhiEvent;
use phi_sdk::agent_instance::{AgentInstanceEvent, AgentInstanceId, AgentInstanceStatus};
use phi_sdk::agent_manager::{AgentFinalizationStatus, AgentManager};
use phi_sdk::lifecycle::{SessionEndEvent, SessionEndReason, SessionStartReason};
use tokio::sync::{Notify, broadcast, watch};

use crate::runtime::preparation::{
    BranchNavigation, RuntimeConfiguration, StartupSelection, StartupSession,
};
use crate::session::{Session, storage};

#[cfg(test)]
use super::binding::AgentSessionSnapshot;
use super::binding::{AgentSession, RuntimeView, SessionNotices};
use super::manager::{SaveOperation, SavedSessionLocator, SessionManager};
#[cfg(test)]
use crate::runtime::RuntimeBuildOptions;
use crate::runtime::{
    ModelRequirement, PreparedAgentRuntime, RuntimePreparation, ensure_master_session,
};
use crate::session::SavedBoundary;

#[derive(Debug)]
pub(crate) struct ActiveSessionDeletion(AgentInstanceId);

impl std::fmt::Display for ActiveSessionDeletion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "cannot delete an associated session `{}`; stop the Agent first",
            self.0
        )
    }
}

impl std::error::Error for ActiveSessionDeletion {}

enum CheckpointTrigger {
    Explicit,
    Observer,
}

async fn checkpoint(
    agent_session: &AgentSession,
    trigger: CheckpointTrigger,
) -> anyhow::Result<()> {
    let _checkpoint = agent_session.checkpoint_guard().await;
    let operation = SaveOperation::Checkpoint;
    let attempt = agent_session.begin_save(operation).await;
    let mut result = agent_session.checkpoint_history().await;
    let mut attempts = 1;
    if matches!(trigger, CheckpointTrigger::Observer) && result.is_err() {
        tokio::task::yield_now().await;
        attempts += 1;
        result = agent_session.checkpoint_history().await;
    }
    agent_session
        .complete_save(attempt, operation, attempts, result.as_ref())
        .await;
    result.map(|_| ())
}

async fn watch_checkpoints(
    mut events: broadcast::Receiver<AgentInstanceEvent>,
    agent_session: Weak<AgentSession>,
    checkpoint_requested: Arc<Notify>,
    mut finalization: watch::Receiver<AgentFinalizationStatus>,
    associations: Weak<SessionBindings>,
) {
    checkpoint_requested.notify_one();
    loop {
        let should_save = tokio::select! {
            changed = finalization.changed() => {
                if changed.is_err() { break; }
                finalization.borrow_and_update();
                true
            },
            _ = checkpoint_requested.notified() => true,
            event = events.recv() => {
                match event {
                    Ok(AgentInstanceEvent::Phi(envelope)) => matches!(
                        envelope.event,
                        PhiEvent::TurnFinished { .. } | PhiEvent::TurnFailed { .. }
                    ),
                    Ok(AgentInstanceEvent::HistoryChanged | AgentInstanceEvent::RunCancelled { .. } | AgentInstanceEvent::Subagent(_))
                    | Err(broadcast::error::RecvError::Lagged(_))
                    | Ok(AgentInstanceEvent::Stopped) => true,
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => false,
                }
            },
        };
        if should_save {
            let Some(agent_session) = agent_session.upgrade() else {
                break;
            };
            let Some(owner) = associations.upgrade() else {
                break;
            };
            if agent_session.instance().finalization().is_some() {
                if owner.finalize_agent_session(&agent_session).await.is_ok() {
                    break;
                }
            } else {
                drop(owner);
                let _ = checkpoint(&agent_session, CheckpointTrigger::Observer).await;
            }
        }
    }
}

type AgentSessions = RwLock<HashMap<AgentInstanceId, Arc<AgentSession>>>;

/// Owns process-local bindings until finalization succeeds.
pub(crate) struct SessionBindings {
    manager: AgentManager,
    workflows: Arc<phi_sdk::workflow::WorkflowRuntime>,
    membership: tokio::sync::Mutex<()>,
    agent_sessions: Arc<AgentSessions>,
    session_locks: RwLock<HashMap<AgentInstanceId, crate::session::storage::SessionLock>>,
    retired_notices: Mutex<Vec<SessionNotices>>,
}

struct SessionAdmission {
    session: Session,
    // Keep the candidate out of nested startup and replacement futures.
    prepared: Box<PreparedAgentRuntime>,
    persist: bool,
    lock: Option<storage::SessionLock>,
}

pub(in crate::runtime) struct PreparedSession {
    associations: Arc<SessionBindings>,
    admission: SessionAdmission,
    reason: phi_sdk::lifecycle::SessionStartReason,
}

impl PreparedSession {
    pub(in crate::runtime) fn new(
        associations: Arc<SessionBindings>,
        session: Session,
        prepared: PreparedAgentRuntime,
        reason: phi_sdk::lifecycle::SessionStartReason,
        persist: bool,
        lock: Option<storage::SessionLock>,
    ) -> Self {
        Self {
            associations,
            admission: SessionAdmission {
                session,
                prepared: Box::new(prepared),
                persist,
                lock,
            },
            reason,
        }
    }

    pub(in crate::runtime) fn replace(
        self,
        outgoing: &AgentInstanceId,
        previous_session: Option<String>,
        end: phi_sdk::lifecycle::SessionEndEvent,
    ) -> impl Future<Output = anyhow::Result<Arc<AgentSession>>> + '_ {
        let start = phi_sdk::lifecycle::SessionStartEvent {
            reason: self.reason,
            related_session: previous_session,
        };
        // Keep the admission and nested transition off the caller's async stack.
        Box::pin(async move {
            self.associations
                .replace_session(outgoing, self.admission, start, end)
                .await
        })
    }

    async fn replace_linked(
        self,
        outgoing: &AgentInstanceId,
        previous: &Session,
        reason: SessionEndReason,
    ) -> anyhow::Result<Arc<AgentSession>> {
        let previous_path = storage::session_path(previous);
        let target_path = storage::session_path(&self.admission.session);
        self.replace(
            outgoing,
            Some(previous_path.to_string_lossy().into_owned()),
            SessionEndEvent {
                reason,
                related_session: Some(target_path.to_string_lossy().into_owned()),
            },
        )
        .await
    }

    pub(in crate::runtime) async fn start(self) -> anyhow::Result<Arc<AgentSession>> {
        self.associations
            .insert_prepared(self.admission, self.reason, None)
            .await
    }

    pub(in crate::runtime) async fn start_with_publication(
        self,
        publish: impl FnOnce(&Arc<AgentSession>) -> anyhow::Result<()> + Send + 'static,
    ) -> anyhow::Result<Arc<AgentSession>> {
        tokio::spawn(async move {
            let binding = self.start().await?;
            publish(&binding)?;
            Ok(binding)
        })
        .await?
    }
}

impl SessionAdmission {
    fn reserve(&mut self) -> anyhow::Result<()> {
        ensure_master_candidate(&mut self.session, &self.prepared)?;
        if self.lock.is_none() {
            self.lock = SessionManager::reserve(&self.session, self.persist.into())?;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct SessionAccess {
    id: AgentInstanceId,
    associations: Arc<SessionBindings>,
}

impl SessionAccess {
    pub(crate) fn id(&self) -> &AgentInstanceId {
        &self.id
    }

    pub(crate) fn binding(&self) -> anyhow::Result<Arc<AgentSession>> {
        self.associations
            .find(&self.id)?
            .ok_or_else(|| anyhow::anyhow!("missing Session association for agent `{}`", self.id))
    }

    pub(in crate::runtime) fn retain_notices(
        &self,
        resources: &phi_sdk::agent_instance::AgentRuntimeResources,
    ) -> anyhow::Result<()> {
        self.associations
            .retired_notices
            .lock()
            .map_err(|_| anyhow::anyhow!("retired Session notices are unavailable"))?
            .push(SessionNotices::take(self.id.clone(), resources)?);
        Ok(())
    }

    pub(crate) fn pending_interactions(
        &self,
    ) -> anyhow::Result<Vec<phi_sdk::interaction::InteractionEnvelope>> {
        Ok(self
            .associations
            .find(&self.id)?
            .map(|binding| binding.instance().snapshot().pending_interactions)
            .unwrap_or_default())
    }

    pub(crate) fn interaction_sessions(&self) -> anyhow::Result<Vec<Arc<AgentSession>>> {
        let root = self.binding()?;
        ensure_attachable(&root)?;
        Ok(self
            .associations
            .scoped_sessions(&root)?
            .into_iter()
            .filter(|binding| ensure_attachable(binding).is_ok())
            .collect())
    }

    pub(crate) async fn checkpoint(&self) -> anyhow::Result<()> {
        self.associations.checkpoint_transcript(&self.id).await
    }

    pub(crate) async fn child(&self, instance_id: &str) -> anyhow::Result<Self> {
        let parent = self.binding()?;
        ensure_attachable(&parent)?;
        let link = parent
            .subagents()
            .await?
            .into_iter()
            .find(|link| link.child_agent_id == instance_id)
            .ok_or_else(|| anyhow::anyhow!("unknown subagent `{instance_id}`"))?;
        let access = Self {
            id: AgentInstanceId::new(&link.child_agent_id),
            associations: self.associations.clone(),
        };
        let child = access.binding()?;
        ensure_attachable(&child)?;
        anyhow::ensure!(
            child.session().await.id == link.child_session_id,
            "child Session does not match the parent child link"
        );
        Ok(access)
    }

    pub(crate) async fn send_message(
        &self,
        target: &AgentInstanceId,
        message: String,
    ) -> anyhow::Result<phi_sdk::agent_manager::AgentMessageReceipt> {
        self.child(target.as_str()).await?;
        Ok(self
            .associations
            .manager
            .for_agent(&self.id)?
            .send_message(target, message)
            .await?)
    }

    pub(in crate::runtime) fn child_view_source_changed(
        &self,
        id: &str,
        generation: Option<&str>,
    ) -> anyhow::Result<bool> {
        let child = self.associations.find(&AgentInstanceId::new(id))?;
        Ok(match child {
            Some(child) => Some(child.runtime().generation_id()) != generation,
            None => generation.is_some() && self.binding()?.persists(),
        })
    }

    pub(crate) async fn subagent_view(
        &self,
        instance_id: &str,
    ) -> anyhow::Result<crate::runtime::SubagentView> {
        let parent = self.binding()?;
        let link = parent
            .subagents()
            .await?
            .into_iter()
            .find(|link| link.child_agent_id == instance_id)
            .ok_or_else(|| anyhow::anyhow!("unknown subagent `{instance_id}`"))?;
        let view = if let Some(child) = self
            .associations
            .find(&AgentInstanceId::new(&link.child_agent_id))?
        {
            let recovery = child.recovery().await?;
            crate::runtime::SubagentView {
                link,
                session: recovery.session,
                live_run: recovery.snapshot.instance.live_run,
                compact_enabled: recovery.declarations.capabilities.compact_enabled,
                generation_id: Some(recovery.declarations.generation_id),
            }
        } else {
            let session_id = link.child_session_id.clone();
            let session =
                tokio::task::spawn_blocking(move || SessionManager::read(&session_id)).await??;
            crate::runtime::SubagentView {
                link,
                session,
                live_run: None,
                compact_enabled: None,
                generation_id: None,
            }
        };
        view.session.validate_parent(&parent.session().await)?;
        anyhow::ensure!(
            view.session.id == view.link.child_session_id,
            "child Session does not match the parent child link"
        );
        Ok(view)
    }
}

impl SessionBindings {
    pub(crate) fn running_hook_count(&self) -> anyhow::Result<usize> {
        Ok(self
            .agent_sessions()?
            .iter()
            .map(|agent| agent.runtime().sdk_resources().running_hook_count())
            .sum())
    }

    pub(crate) fn take_notices(&self) -> anyhow::Result<Vec<SessionNotices>> {
        let mut notices = self
            .retired_notices
            .lock()
            .map_err(|_| anyhow::anyhow!("retired Session notices are unavailable"))?;
        for agent in self.agent_sessions()? {
            notices.push(agent.take_notices()?);
        }
        notices.retain(|notice| {
            !notice.hook_notices.is_empty() || !notice.extension_notifications.is_empty()
        });
        Ok(std::mem::take(&mut *notices))
    }

    pub(crate) fn has_associations(&self) -> anyhow::Result<bool> {
        Ok(!self.agent_sessions()?.is_empty())
    }

    pub(crate) fn session_access(self: &Arc<Self>, id: &AgentInstanceId) -> SessionAccess {
        SessionAccess {
            id: id.clone(),
            associations: self.clone(),
        }
    }

    pub(in crate::runtime) async fn start_agent_session(
        self: &Arc<Self>,
        agent_session: &Arc<AgentSession>,
        reason: phi_sdk::lifecycle::SessionStartReason,
        related_session: Option<&str>,
    ) {
        self.observe(agent_session).await;
        let mut finalization = agent_session
            .instance()
            .subscribe_finalization()
            .expect("Session association requires SDK registration");
        tokio::select! {
            biased;
            _ = finalization.wait_for(|status| !matches!(status, phi_sdk::agent_manager::AgentFinalizationStatus::Open)) => {},
            _ = agent_session.session_started(reason, related_session) => {},
        }
    }
}

impl SessionBindings {
    #[cfg(test)]
    pub(crate) async fn create(
        self: &Arc<Self>,
        preparation: &RuntimePreparation,
        session: Session,
        options: RuntimeBuildOptions<'_>,
        reason: phi_sdk::lifecycle::SessionStartReason,
        persist: bool,
    ) -> anyhow::Result<Arc<AgentSession>> {
        ensure_master_session(&session)?;
        let prepared = preparation.prepare_initial(options).await?;
        PreparedSession::new(self.clone(), session, prepared, reason, persist, None)
            .start()
            .await
    }

    /// An absent binding allows disk fallback; a closing binding does not.
    pub(crate) fn find_attachable(
        &self,
        id: &AgentInstanceId,
    ) -> anyhow::Result<Option<Arc<AgentSession>>> {
        self.find(id)?
            .map(|agent_session| {
                ensure_attachable(&agent_session)?;
                Ok(agent_session)
            })
            .transpose()
    }

    pub(crate) fn get(&self, id: &AgentInstanceId) -> anyhow::Result<Arc<AgentSession>> {
        self.find(id)?
            .ok_or_else(|| anyhow::anyhow!("missing Session association for agent `{id}`"))
    }

    pub(crate) async fn stop_scoped_workflow(
        &self,
        root: &Arc<AgentSession>,
        run: phi_sdk::workflow::WorkflowRunId,
    ) -> anyhow::Result<Option<phi_sdk::workflow::WorkflowSnapshot>> {
        for binding in self.scoped_sessions(root)? {
            let Some(registration) = binding.instance().registration_id() else {
                continue;
            };
            if binding
                .workflow_views(registration)?
                .iter()
                .any(|view| view.snapshot.id() == run)
            {
                return binding.stop_workflow(registration, run).await.map(Some);
            }
        }
        Ok(None)
    }

    // Adapter input admission must already be closed; this does not fence new submissions.
    pub(crate) async fn wait_for_quiescence(
        &self,
        root: &Arc<AgentSession>,
        event_boundary: Option<String>,
    ) -> anyhow::Result<()> {
        loop {
            root.instance().wait_for_quiescence(None).await?;
            let bindings = self.scoped_sessions(root)?;
            let runs = workflow_ids(&bindings);
            for binding in bindings {
                binding.settle_workflow_deliveries().await?;
            }
            root.instance().wait_for_quiescence(None).await?;
            // Terminal feedback may launch another run, including on an ordinary child.
            if runs == workflow_ids(&self.scoped_sessions(root)?) {
                root.instance().wait_for_quiescence(event_boundary).await?;
                return Ok(());
            }
        }
    }

    fn scoped_sessions(&self, root: &Arc<AgentSession>) -> anyhow::Result<Vec<Arc<AgentSession>>> {
        anyhow::ensure!(
            self.find(root.instance().id())?
                .is_some_and(|binding| Arc::ptr_eq(&binding, root)),
            "root Session association has changed"
        );
        let candidates = self.agent_sessions()?;
        let mut bindings = vec![root.clone()];
        let mut index = 0;
        while index < bindings.len() {
            let parent = bindings[index].instance().id().clone();
            for candidate in &candidates {
                if candidate.creator_id() == Some(&parent)
                    && !bindings
                        .iter()
                        .any(|binding| Arc::ptr_eq(binding, candidate))
                {
                    bindings.push(candidate.clone());
                }
            }
            index += 1;
        }
        Ok(bindings)
    }

    #[cfg(test)]
    pub(crate) async fn list(&self) -> anyhow::Result<Vec<AgentSessionSnapshot>> {
        let agents = self.agent_sessions()?;
        let mut snapshots = Vec::with_capacity(agents.len());
        for agent in agents {
            snapshots.push(agent.snapshot().await);
        }
        Ok(snapshots)
    }
}

fn workflow_ids(
    bindings: &[Arc<AgentSession>],
) -> std::collections::HashSet<phi_sdk::workflow::WorkflowRunId> {
    bindings
        .iter()
        .flat_map(|binding| binding.workflow_run_ids())
        .collect()
}

impl SessionBindings {
    async fn replace_session(
        self: &Arc<Self>,
        current_id: &AgentInstanceId,
        mut admission: SessionAdmission,
        start: phi_sdk::lifecycle::SessionStartEvent,
        end: phi_sdk::lifecycle::SessionEndEvent,
    ) -> anyhow::Result<Arc<AgentSession>> {
        let _membership = self.membership.lock().await;
        let target_id = AgentInstanceId::new(admission.session.id.to_string());
        if &target_id == current_id {
            anyhow::bail!("Session transition requires a different Session ID");
        }
        let existing = self.find(&target_id)?;
        if let Some(agent_session) = &existing {
            ensure_attachable(agent_session)?;
        }
        if existing.is_none() {
            admission.reserve()?;
        }
        drop(_membership);
        let associations = self.clone();
        let current = self.get(current_id)?;
        tokio::spawn(async move {
            associations
                .stop_agent_session(current, end.reason, end.related_session.as_deref())
                .await?;
            if let Some(agent_session) = existing {
                ensure_attachable(&agent_session)?;
                return Ok(agent_session);
            }
            associations
                .insert_prepared(admission, start.reason, start.related_session.as_deref())
                .await
        })
        .await?
    }

    pub(crate) async fn stop(
        self: &Arc<Self>,
        id: &AgentInstanceId,
        reason: phi_sdk::lifecycle::SessionEndReason,
    ) -> anyhow::Result<Session> {
        let agent_session = self.get(id)?;
        let associations = self.clone();
        tokio::spawn(async move {
            associations
                .stop_agent_session(agent_session, reason, None)
                .await
        })
        .await?
    }

    pub(crate) async fn shutdown(
        self: &Arc<Self>,
        reason: phi_sdk::lifecycle::SessionEndReason,
    ) -> anyhow::Result<Vec<Session>> {
        let associations = self.clone();
        tokio::spawn(async move {
            associations.workflows.shutdown().await?;
            let agent_sessions = associations.agent_sessions()?;
            let mut capture_errors = Vec::new();
            for agent_session in &agent_sessions {
                agent_session.close_workflow_admission().await;
                if let Err(error) = agent_session.settle_workflow_deliveries().await {
                    capture_errors
                        .push(error.context(format!("Agent {}", agent_session.instance().id())));
                }
                agent_session.request_session_end(reason, None).await;
            }
            let stopped = associations.manager.shutdown().await;
            for agent_session in &agent_sessions {
                wait_for_finalization(agent_session).await?;
            }
            let saved = associations.reconcile_finalizations().await;
            finalization_result(
                capture_errors,
                stopped.map(|_| ()).map_err(Into::into),
                saved,
            )?;
            let mut sessions = Vec::with_capacity(agent_sessions.len());
            for agent_session in agent_sessions {
                sessions.push(agent_session.session().await);
            }
            Ok(sessions)
        })
        .await?
    }
}

impl SessionBindings {
    async fn insert_prepared(
        self: &Arc<Self>,
        admission: SessionAdmission,
        reason: phi_sdk::lifecycle::SessionStartReason,
        related_session: Option<&str>,
    ) -> anyhow::Result<Arc<AgentSession>> {
        let associations = self.clone();
        let related_session = related_session.map(ToString::to_string);
        tokio::spawn(async move {
            let membership = associations.membership.lock().await;
            let agent_session = associations.insert_prepared_locked(admission).await?;
            drop(membership);
            associations
                .start_agent_session(&agent_session, reason, related_session.as_deref())
                .await;
            ensure_attachable(&agent_session)?;
            Ok(agent_session)
        })
        .await?
    }

    async fn insert_prepared_locked(
        self: &Arc<Self>,
        mut admission: SessionAdmission,
    ) -> anyhow::Result<Arc<AgentSession>> {
        let expected_id = AgentInstanceId::new(admission.session.id.to_string());
        anyhow::ensure!(
            self.find(&expected_id)?.is_none(),
            "Session association for agent `{expected_id}` already exists"
        );
        admission.reserve()?;
        let SessionAdmission {
            session,
            prepared,
            persist,
            lock: session_lock,
        } = admission;
        let (prepared_instance, runtime) = prepared.into_parts();
        let team_root = (runtime.team_capability
            == phi_sdk::agent_manager::TeamCapability::Enabled)
            .then(|| {
                phi_sdk::agent_manager::TeamStorageRoot::new(std::path::absolute(
                    crate::config::settings::phi_path().join("teams"),
                )?)
                .map_err(anyhow::Error::from)
            })
            .transpose()?;
        let instance = match team_root {
            Some(root) => {
                self.manager
                    .register_agent_with_new_team(prepared_instance, root)
                    .await?
            }
            None => self.manager.register_agent(prepared_instance)?,
        };
        let agent_session = AgentSession::new(instance, session, runtime, persist);
        if let Err(error) = self.register_agent_session(&agent_session, session_lock) {
            return match agent_session.instance().stop().await {
                Ok(_) => Err(error),
                Err(cleanup) => Err(anyhow::anyhow!(
                    "Session association failed: {error}; cleanup failed: {cleanup}"
                )),
            };
        }
        Ok(agent_session)
    }
}

impl SessionBindings {
    pub(in crate::runtime) async fn associate_child_session(
        &self,
        creator_id: &AgentInstanceId,
        mut session: Session,
        runtime: crate::runtime::SessionRuntime,
        instance: phi_sdk::agent_instance::AgentInstance,
        cancellation: &mut tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<Arc<AgentSession>> {
        anyhow::ensure!(
            instance.id().as_str() == session.id.as_str()
                && session.creator_id() == Some(creator_id)
                && std::path::Path::new(session.working_dir.as_str())
                    == instance.snapshot().working_dir,
            "child association identity mismatch"
        );
        session.bind_task_list(instance.task_list())?;
        session.set_transcript(instance.transcript().await?);
        let parent = self.find(creator_id)?.ok_or_else(|| {
            anyhow::anyhow!("missing Session association for agent `{creator_id}`")
        })?;
        session.validate_parent(&parent.session().await)?;
        let persist = parent.persists();
        let session_lock = tokio::task::spawn_blocking({
            let session = session.clone();
            move || SessionManager::reserve_and_save(&session, persist.into())
        })
        .await??;
        let membership = tokio::select! {
            biased;
            _ = async { let _ = cancellation.wait_for(|cancelled| *cancelled).await; } => anyhow::bail!("subagent cancelled before association"),
            membership = self.membership.lock() => membership,
        };
        let current_parent = self.find(parent.instance().id())?.ok_or_else(|| {
            anyhow::anyhow!(
                "missing Session association for agent `{}`",
                parent.instance().id()
            )
        })?;
        ensure_attachable(&current_parent)?;
        let agent_session = AgentSession::new(instance, session, runtime, persist);
        self.register_agent_session(&agent_session, session_lock)?;
        drop(membership);
        Ok(agent_session)
    }
}

impl SessionBindings {
    pub(crate) fn new(
        manager: AgentManager,
        workflows: Arc<phi_sdk::workflow::WorkflowRuntime>,
    ) -> Arc<Self> {
        let agent_sessions = Arc::new(RwLock::new(HashMap::new()));
        Arc::new(Self {
            manager,
            workflows,
            membership: tokio::sync::Mutex::new(()),
            agent_sessions,
            session_locks: RwLock::new(HashMap::new()),
            retired_notices: Mutex::default(),
        })
    }

    async fn observe(self: &Arc<Self>, agent_session: &Arc<AgentSession>) {
        let task = tokio::spawn(watch_checkpoints(
            agent_session.instance().subscribe(),
            Arc::downgrade(agent_session),
            agent_session.checkpoint_wakeup(),
            agent_session
                .instance()
                .subscribe_finalization()
                .expect("Session association requires SDK registration"),
            Arc::downgrade(self),
        ));
        agent_session.install_checkpoint_observer(task).await;
    }

    async fn checkpoint_transcript(&self, id: &AgentInstanceId) -> anyhow::Result<()> {
        let agent_session = self
            .find(id)?
            .ok_or_else(|| anyhow::anyhow!("missing Session association for agent `{id}`"))?;
        tokio::spawn(async move { checkpoint(&agent_session, CheckpointTrigger::Explicit).await })
            .await
            .map_err(|error| anyhow::anyhow!("Session checkpoint task failed: {error}"))?
    }

    pub(crate) fn delete_session(&self, id: &str) -> anyhow::Result<()> {
        let id = AgentInstanceId::new(id);
        if self.find(&id)?.is_some() {
            return Err(ActiveSessionDeletion(id).into());
        }
        SessionManager::delete(id.as_str())
    }

    fn register_agent_session(
        &self,
        agent_session: &Arc<AgentSession>,
        session_lock: Option<crate::session::storage::SessionLock>,
    ) -> anyhow::Result<()> {
        let id = agent_session.instance().id().clone();
        let mut agents = self
            .agent_sessions
            .write()
            .map_err(|_| anyhow::anyhow!("Session association registry is unavailable"))?;
        let mut locks = self
            .session_locks
            .write()
            .map_err(|_| anyhow::anyhow!("session lock registry is unavailable"))?;
        anyhow::ensure!(
            !agents.contains_key(&id),
            "Session association for agent `{id}` already exists"
        );
        agent_session
            .runtime()
            .workflow_tool
            .bind(agent_session, &self.workflows);
        agents.insert(id.clone(), agent_session.clone());
        if let Some(lock) = session_lock {
            locks.insert(id, lock);
        }
        drop(locks);
        drop(agents);
        crate::runtime::mcp::observe(agent_session);
        Ok(())
    }
}

impl SessionBindings {
    pub(in crate::runtime) async fn discard_child_session(
        &self,
        child: &Arc<AgentSession>,
    ) -> anyhow::Result<()> {
        child
            .request_session_end(SessionEndReason::Quit, None)
            .await;
        self.finalize_agent_session(child).await?;
        Ok(())
    }
}

impl SessionBindings {
    async fn stop_agent_session(
        &self,
        agent_session: Arc<AgentSession>,
        reason: SessionEndReason,
        related_session: Option<&str>,
    ) -> anyhow::Result<Session> {
        agent_session.close_workflow_admission().await;
        if let Some(registration) = agent_session.instance().registration_id() {
            self.workflows.stop_owned(registration).await?;
        }
        let capture_errors = agent_session
            .settle_workflow_deliveries()
            .await
            .err()
            .into_iter()
            .collect();
        agent_session
            .request_session_end(reason, related_session)
            .await;
        if agent_session
            .instance()
            .finalization()
            .is_none_or(|result| result.cleanup_error.is_some())
        {
            let stopped = match agent_session.instance().stop().await {
                Ok(_) | Err(phi_sdk::agent_instance::AgentInstanceError::Stopped) => Ok(()),
                Err(error) => Err(error.into()),
            };
            wait_for_finalization(&agent_session).await?;
            let saved = self.reconcile_finalizations().await;
            finalization_result(capture_errors, stopped, saved)?;
        } else {
            finalization_result(capture_errors, Ok(()), self.reconcile_finalizations().await)?;
        }
        Ok(agent_session.session().await)
    }
}

impl SessionBindings {
    fn agent_sessions(&self) -> anyhow::Result<Vec<Arc<AgentSession>>> {
        let mut agent_sessions = self
            .agent_sessions
            .read()
            .map_err(|_| anyhow::anyhow!("Session association registry is unavailable"))?
            .values()
            .cloned()
            .collect::<Vec<_>>();
        agent_sessions.sort_by(|left, right| {
            left.instance()
                .id()
                .as_str()
                .cmp(right.instance().id().as_str())
        });
        Ok(agent_sessions)
    }

    async fn reconcile_finalizations(&self) -> anyhow::Result<Vec<Session>> {
        let mut sessions = Vec::new();
        let mut failures = Vec::new();
        for agent_session in self.agent_sessions()? {
            if agent_session.instance().finalization().is_none() {
                continue;
            }
            match self.finalize_agent_session(&agent_session).await {
                Ok(Some(session)) => sessions.push(session),
                Ok(None) => {}
                Err(error) => failures.push(format!("{}: {error}", agent_session.instance().id())),
            }
        }
        anyhow::ensure!(
            failures.is_empty(),
            "Session finalization failed: {}",
            failures.join("; ")
        );
        Ok(sessions)
    }

    pub(in crate::runtime) async fn finalize_agent_session(
        &self,
        agent_session: &Arc<AgentSession>,
    ) -> anyhow::Result<Option<Session>> {
        agent_session.close_workflow_admission().await;
        agent_session.settle_workflow_deliveries().await?;
        let _checkpoint = agent_session.checkpoint_guard().await;
        let id = agent_session.instance().id().clone();
        if self
            .find(&id)?
            .is_none_or(|current| !Arc::ptr_eq(&current, agent_session))
        {
            return Ok(None);
        }
        let operation = SaveOperation::Finalization;
        let attempt = agent_session.begin_save(operation).await;
        let result = self.save_final_session(agent_session).await;
        agent_session
            .complete_save(
                attempt,
                operation,
                1,
                result.as_ref().map(|(_, boundary)| boundary),
            )
            .await;
        let (session, _) = result?;
        {
            let mut notices = self
                .retired_notices
                .lock()
                .map_err(|_| anyhow::anyhow!("retired Session notices are unavailable"))?;
            notices.push(agent_session.take_notices()?);
            self.remove_agent_session(agent_session)?;
        }
        agent_session.stop_checkpoint_observer().await;
        Ok(Some(session))
    }

    async fn save_final_session(
        &self,
        agent_session: &AgentSession,
    ) -> anyhow::Result<(Session, Option<SavedBoundary>)> {
        let instance = agent_session.instance();
        let finalization = instance
            .finalization()
            .ok_or_else(|| anyhow::anyhow!("registration finalization is not ready"))?;
        anyhow::ensure!(
            Some(finalization.registration_id) == instance.registration_id()
                && finalization.instance_id == *instance.id(),
            "registration finalization identity mismatch"
        );
        if let Some(error) = finalization.cleanup_error {
            anyhow::bail!("SDK finalization failed: {error}");
        }
        let view = finalization
            .view
            .ok_or_else(|| anyhow::anyhow!("final canonical recovery is unavailable"))?;
        agent_session.end_and_save_session(view.transcript).await
    }

    fn remove_agent_session(&self, agent_session: &Arc<AgentSession>) -> anyhow::Result<()> {
        let id = agent_session.instance().id().clone();
        let mut agent_sessions = self
            .agent_sessions
            .write()
            .map_err(|_| anyhow::anyhow!("Session association registry is unavailable"))?;
        let mut locks = self
            .session_locks
            .write()
            .map_err(|_| anyhow::anyhow!("session lock registry is unavailable"))?;
        let released_lock = if agent_sessions
            .get(&id)
            .is_some_and(|current| Arc::ptr_eq(current, agent_session))
        {
            agent_sessions.remove(&id);
            locks.remove(&id)
        } else {
            None
        };
        drop(locks);
        drop(agent_sessions);
        drop(released_lock);
        Ok(())
    }

    pub(in crate::runtime) fn find(
        &self,
        id: &AgentInstanceId,
    ) -> anyhow::Result<Option<Arc<AgentSession>>> {
        Ok(self
            .agent_sessions
            .read()
            .map_err(|_| anyhow::anyhow!("Session association registry is unavailable"))?
            .get(id)
            .cloned())
    }
}

async fn wait_for_finalization(agent_session: &AgentSession) -> anyhow::Result<()> {
    let mut status = agent_session
        .instance()
        .subscribe_finalization()
        .expect("Session association requires SDK registration");
    status
        .wait_for(|status| {
            !matches!(
                status,
                phi_sdk::agent_manager::AgentFinalizationStatus::Closing
            )
        })
        .await
        .map_err(|_| anyhow::anyhow!("registration finalization is unavailable"))?;
    Ok(())
}

fn finalization_result(
    capture_errors: Vec<anyhow::Error>,
    stopped: anyhow::Result<()>,
    saved: anyhow::Result<Vec<Session>>,
) -> anyhow::Result<Vec<Session>> {
    let mut failures: Vec<_> = capture_errors
        .into_iter()
        .map(|error| error.context("Workflow capture failed"))
        .collect();
    if let Err(error) = stopped {
        failures.push(error.context("SDK stop failed"));
    }
    let sessions = match saved {
        Ok(sessions) => sessions,
        Err(error) => {
            failures.push(error);
            Vec::new()
        }
    };
    let diagnostic = failures
        .iter()
        .map(|error| format!("{error:#}"))
        .collect::<Vec<_>>()
        .join("; ");
    match failures.into_iter().next() {
        Some(error) => Err(error.context(diagnostic)),
        None => Ok(sessions),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct NewSessionOptions {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub switch: Option<String>,
    pub persist: bool,
}

pub(crate) struct AcceptedTransition {
    pub(crate) attachment: crate::runtime::attachment::AgentAttachment,
    pub(crate) accepted: RuntimeView,
    pub(crate) navigation_error: Option<String>,
}

/// Prepares and activates a Session for independent startup or local replacement.
#[derive(Clone)]
pub(crate) struct SessionActivation {
    sessions: Arc<SessionBindings>,
    preparation: Arc<RuntimePreparation>,
    configuration: Arc<RuntimeConfiguration>,
}

pub(crate) struct LocalStartup {
    activation: SessionActivation,
    session: Session,
    selection: StartupSelection,
    persist: bool,
    lock: Option<storage::SessionLock>,
}

impl LocalStartup {
    pub(crate) fn provider_model(&self) -> (&str, &str) {
        (&self.session.provider, &self.session.model)
    }

    pub(crate) async fn start(self) -> anyhow::Result<Arc<AgentSession>> {
        self.activation
            .prepare_startup(self.session, self.persist, self.lock, Some(self.selection))
            .await?
            .start()
            .await
    }
}

impl SessionActivation {
    pub(in crate::runtime) fn startup_dir(&self) -> &std::path::Path {
        self.configuration.session_startup_dir()
    }

    async fn recover_saved(
        &self,
        locator: SavedSessionLocator<'_>,
    ) -> anyhow::Result<(Session, Option<crate::session::storage::SessionLock>)> {
        let saved = SessionManager::locate_saved(locator)?;
        if let Some(agent) = self
            .sessions
            .find_attachable(&AgentInstanceId::new(saved.id()))?
        {
            let session = agent.recovery().await?.session;
            saved.validate(&session)?;
            return Ok((session, None));
        }
        let (session, lock) = saved.open()?;
        Ok((session, Some(lock)))
    }

    pub(crate) fn new(
        sessions: Arc<SessionBindings>,
        preparation: Arc<RuntimePreparation>,
    ) -> anyhow::Result<Self> {
        let configuration = preparation.configuration()?.clone();
        Ok(Self {
            sessions,
            preparation,
            configuration,
        })
    }

    pub(crate) async fn start_saved_session(
        &self,
        id: &str,
        persist: bool,
    ) -> anyhow::Result<Arc<AgentSession>> {
        self.prepare_saved_session(id, persist).await?.start().await
    }

    pub(in crate::runtime) async fn prepare_saved_session(
        &self,
        id: &str,
        persist: bool,
    ) -> anyhow::Result<PreparedSession> {
        let (mut session, lock) = SessionManager::open(SavedSessionLocator::Id(id))?;
        let prepared = self
            .configuration
            .prepare_saved_runtime(&self.preparation, &mut session)
            .await?;
        ensure_master_session(&session)?;
        Ok(PreparedSession::new(
            self.sessions.clone(),
            session,
            prepared,
            SessionStartReason::Startup,
            persist,
            Some(lock),
        ))
    }

    pub(crate) async fn start_new_session(
        &self,
        params: NewSessionOptions,
    ) -> anyhow::Result<Arc<AgentSession>> {
        self.prepare_new_session(params).await?.start().await
    }

    pub(in crate::runtime) async fn prepare_new_session(
        &self,
        params: NewSessionOptions,
    ) -> anyhow::Result<PreparedSession> {
        self.prepare_new_session_in(params, None).await
    }

    pub(in crate::runtime) async fn prepare_new_session_in(
        &self,
        params: NewSessionOptions,
        working_dir: Option<std::path::PathBuf>,
    ) -> anyhow::Result<PreparedSession> {
        let persist = params.persist;
        let (session, prepared) = self
            .configuration
            .prepare_fresh_runtime(&self.preparation, params, working_dir)
            .await?;
        Ok(PreparedSession::new(
            self.sessions.clone(),
            session,
            prepared,
            SessionStartReason::Startup,
            persist,
            None,
        ))
    }

    #[cfg(test)]
    pub(crate) async fn start_session(
        &self,
        session: Session,
        persist: bool,
    ) -> anyhow::Result<Arc<AgentSession>> {
        self.prepare_from_session(session, persist)
            .await?
            .start()
            .await
    }

    pub(crate) fn prepare_local_startup(
        &self,
        mut session: Session,
        persist: bool,
        lock: Option<storage::SessionLock>,
        requirement: ModelRequirement,
    ) -> anyhow::Result<(LocalStartup, Option<String>)> {
        let kind = if lock.is_some() {
            StartupSession::Restored
        } else {
            StartupSession::New
        };
        let (selection, warning) =
            self.configuration
                .resolve_local_startup(&mut session, kind, requirement)?;
        Ok((
            LocalStartup {
                activation: self.clone(),
                session,
                selection,
                persist,
                lock,
            },
            warning,
        ))
    }

    #[cfg(test)]
    pub(in crate::runtime) async fn prepare_from_session(
        &self,
        session: Session,
        persist: bool,
    ) -> anyhow::Result<PreparedSession> {
        self.prepare_startup(session, persist, None, None).await
    }

    async fn prepare_startup(
        &self,
        session: Session,
        persist: bool,
        lock: Option<storage::SessionLock>,
        startup: Option<StartupSelection>,
    ) -> anyhow::Result<PreparedSession> {
        let prepared = self
            .configuration
            .prepare_initial_runtime(&self.preparation, &session, startup)
            .await?;
        Ok(PreparedSession::new(
            self.sessions.clone(),
            session,
            prepared,
            SessionStartReason::Startup,
            persist,
            lock,
        ))
    }

    pub(in crate::runtime) async fn prepare_new_from(
        &self,
        current_id: &AgentInstanceId,
        persist: bool,
    ) -> anyhow::Result<PreparedSession> {
        let (session, prepared) = self
            .configuration
            .prepare_inherited_runtime(&self.preparation, self.sessions.get(current_id)?.as_ref())
            .await?;
        ensure_master_session(&session)?;
        Ok(PreparedSession::new(
            self.sessions.clone(),
            session,
            prepared,
            SessionStartReason::New,
            persist,
            None,
        ))
    }

    pub(crate) async fn replace_with_new(
        &self,
        current_id: &AgentInstanceId,
    ) -> anyhow::Result<AcceptedTransition> {
        let target = self.prepare_new_from(current_id, true).await?;
        self.sessions
            .session_access(current_id)
            .checkpoint()
            .await?;
        let current = self.sessions.get(current_id)?.session().await;
        let agent = target
            .replace_linked(current_id, &current, SessionEndReason::New)
            .await?;
        Ok(AcceptedTransition::capture(self, agent, None).await)
    }

    /// Resume a saved Session under the explicit stop-current policy; selecting current is a no-op.
    /// Validation precedes stop, but failures after stop do not resurrect the outgoing Agent.
    pub(crate) async fn replace_with_saved(
        &self,
        current_id: &AgentInstanceId,
        target: SavedSessionLocator<'_>,
    ) -> anyhow::Result<AcceptedTransition> {
        let current_agent = self.sessions.get(current_id)?;
        let locator = match target {
            SavedSessionLocator::Id(id) | SavedSessionLocator::IdOrPath(id) => id,
        };
        if locator == current_id.as_str() {
            return Ok(AcceptedTransition::capture(self, current_agent, None).await);
        }
        let resume = self.configuration.capture_resume();
        let current = current_agent.session().await;
        let (mut target, lock) = self.recover_saved(target).await?;
        if target.id.as_str() == current_id.as_str() {
            return Ok(AcceptedTransition::capture(self, current_agent, None).await);
        }
        let seed = current_agent.configuration_seed().await?;
        let prepared = resume.prepare(&self.preparation, &mut target, seed).await?;
        let agent = PreparedSession::new(
            self.sessions.clone(),
            target,
            prepared,
            SessionStartReason::Resume,
            true,
            lock,
        )
        .replace_linked(current_id, &current, SessionEndReason::Resume)
        .await?;
        Ok(AcceptedTransition::capture(self, agent, None).await)
    }

    /// Resolve an anchor entry before switching, then navigate without an immediate checkpoint.
    /// After admission the workflow retains both steps; failure returns the accepted target Agent.
    pub(crate) async fn jump_anchor(
        &self,
        current_id: &AgentInstanceId,
        target_id: &str,
        anchor_entry_id: &str,
    ) -> anyhow::Result<AcceptedTransition> {
        let current = self.sessions.get(current_id)?;
        let same_session = target_id.is_empty() || target_id == current_id.as_str();
        let (mut session, lock) = if same_session {
            (current.recovery().await?.session, None)
        } else {
            self.recover_saved(SavedSessionLocator::Id(target_id))
                .await?
        };
        let entry_id = SessionManager::anchor_entry(&session, anchor_entry_id)
            .ok_or_else(|| anyhow::anyhow!("No assistant entry found for selected anchor."))?;
        if same_session {
            let accepted = self
                .preparation
                .navigate_branch(
                    &self.sessions.session_access(current_id),
                    BranchNavigation::Entry { entry_id },
                )
                .await?;
            return Ok(AcceptedTransition::new(self, &current, accepted, None));
        }
        let seed = current.configuration_seed().await?;
        let prepared = self
            .configuration
            .capture_resume()
            .prepare(&self.preparation, &mut session, seed)
            .await?;
        let activation = self.clone();
        let current_id = current_id.clone();
        tokio::spawn(async move {
            let agent = PreparedSession::new(
                activation.sessions.clone(),
                session,
                prepared,
                SessionStartReason::Resume,
                true,
                lock,
            )
            .replace(
                &current_id,
                None,
                SessionEndEvent {
                    reason: SessionEndReason::Resume,
                    related_session: None,
                },
            )
            .await?;
            let navigation = activation
                .preparation
                .navigate_branch(
                    &activation.sessions.session_access(agent.instance().id()),
                    BranchNavigation::Entry { entry_id },
                )
                .await;
            Ok(match navigation {
                Ok(accepted) => AcceptedTransition::new(&activation, &agent, accepted, None),
                Err(error) => {
                    AcceptedTransition::capture(&activation, agent, Some(error.to_string())).await
                }
            })
        })
        .await?
    }
}

impl AcceptedTransition {
    async fn capture(
        activation: &SessionActivation,
        agent: Arc<AgentSession>,
        navigation_error: Option<String>,
    ) -> Self {
        let accepted = agent.current_runtime_view().await;
        Self::new(activation, &agent, accepted, navigation_error)
    }

    fn new(
        activation: &SessionActivation,
        agent: &Arc<AgentSession>,
        accepted: RuntimeView,
        navigation_error: Option<String>,
    ) -> Self {
        Self {
            attachment: crate::runtime::attachment::AgentAttachment::new(
                agent,
                activation.sessions.session_access(agent.instance().id()),
                activation.preparation.clone(),
            ),
            accepted,
            navigation_error,
        }
    }
}

#[cfg(test)]
mod association_tests {
    use super::*;

    #[tokio::test]
    async fn saved_start_holds_lock_while_waiting_for_registration() {
        use crate::runtime::preparation::tests::session_test_runtime;
        use crate::runtime::session::SessionActivation;

        for persist in [false, true] {
            let (root, policy, runtime) = session_test_runtime();
            policy.install(&runtime.preparation);
            let workflows =
                SessionActivation::new(runtime.sessions.clone(), runtime.preparation.clone())
                    .unwrap();
            let mut session =
                crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
            session.working_dir = root.to_string_lossy().into();
            session.transcript.reset_context(None).unwrap();
            storage::save_session(&session).unwrap();
            let path = storage::session_path(&session);
            let membership = runtime.sessions.membership.lock().await;
            let id = session.id.clone();
            let waiter =
                tokio::spawn(async move { workflows.start_saved_session(&id, persist).await });
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !path.with_extension("lock").exists() {
                    assert!(!waiter.is_finished());
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(storage::lock_session_path(&storage::session_path(&session)).is_err());
            assert!(storage::delete_session(&session.id).is_err());
            drop(membership);
            let agent = waiter.await.unwrap().unwrap();
            assert_eq!(agent.instance().id().as_str(), session.id.as_str());
            assert!(storage::lock_session_path(&storage::session_path(&session)).is_err());
            runtime
                .sessions
                .shutdown(SessionEndReason::Quit)
                .await
                .unwrap();
            drop(storage::lock_session(&session).unwrap());
            storage::delete_session(&session.id).unwrap();
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn locked_resume_target_preserves_current_session() {
        use crate::runtime::preparation::tests::session_test_runtime;
        use crate::runtime::session::SessionActivation;

        for persist in [false, true] {
            let (root, policy, runtime) = session_test_runtime();
            policy.install(&runtime.preparation);
            let workflows =
                SessionActivation::new(runtime.sessions.clone(), runtime.preparation.clone())
                    .unwrap();
            let mut current =
                crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
            current.working_dir = root.to_string_lossy().into();
            let agent = workflows.start_session(current, persist).await.unwrap();
            let generation = agent.runtime().generation_id().to_string();
            let mut target =
                crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
            target.working_dir = root.to_string_lossy().into();
            target
                .transcript
                .reset_context(Some("saved target".into()))
                .unwrap();
            storage::save_session(&target).unwrap();
            let lock = storage::lock_session_path(&storage::session_path(&target)).unwrap();

            let path = storage::session_path(&target);
            let journal = std::fs::read(&path).unwrap();
            std::fs::write(&path, b"incomplete concurrent checkpoint\n").unwrap();
            let errors = [
                workflows
                    .start_saved_session(&target.id, persist)
                    .await
                    .err(),
                workflows
                    .replace_with_saved(
                        agent.instance().id(),
                        SavedSessionLocator::Id(target.id.as_str()),
                    )
                    .await
                    .err(),
                workflows
                    .replace_with_saved(
                        agent.instance().id(),
                        SavedSessionLocator::IdOrPath(path.to_str().unwrap()),
                    )
                    .await
                    .err(),
                workflows
                    .jump_anchor(agent.instance().id(), &target.id, &target.id)
                    .await
                    .err(),
            ];
            for error in errors {
                let error = error.expect("locked saved Session must be rejected before reading");
                assert!(
                    error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| { error.kind() == std::io::ErrorKind::WouldBlock }),
                    "expected lock contention before journal parsing: {error:#}"
                );
            }
            std::fs::write(&path, journal).unwrap();
            assert_eq!(
                agent.instance().snapshot().status,
                AgentInstanceStatus::Idle
            );
            assert_eq!(agent.runtime().generation_id(), generation);
            assert!(Arc::ptr_eq(
                &runtime.sessions.get(agent.instance().id()).unwrap(),
                &agent
            ));
            assert!(
                runtime
                    .sessions
                    .get(&AgentInstanceId::new(target.id.as_str()))
                    .is_err()
            );

            drop(lock);
            let transition = workflows
                .replace_with_saved(
                    agent.instance().id(),
                    SavedSessionLocator::Id(target.id.as_str()),
                )
                .await
                .unwrap();
            assert_eq!(transition.attachment.id().as_str(), target.id.as_str());
            runtime
                .sessions
                .shutdown(SessionEndReason::Quit)
                .await
                .unwrap();
            storage::delete_session(target.id.as_str()).unwrap();
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn workflow_child_links_publish_after_readable_association() {
        use clap::Parser;
        use phi_sdk::workflow::{WorkflowLimits, WorkflowRequest, WorkflowStatus};
        use std::time::Duration;

        enum ParentJournal {
            Writable,
            Unwritable,
        }

        tokio::time::timeout(Duration::from_secs(15), async {
            for journal in [ParentJournal::Writable, ParentJournal::Unwritable] {
                let (root, _, runtime) =
                    crate::runtime::preparation::tests::session_test_runtime();
                std::fs::create_dir_all(root.join(".phi/agents")).unwrap();
                std::fs::write(
                    root.join(".phi/agents/probe.md"),
                    "---\nname: probe\ndescription: Probe\n---\nInspect.",
                )
                .unwrap();
                std::fs::write(
                    root.join(".phi/settings.json"),
                    r#"{"defaultProvider":"local","defaultModel":"test","defaultTools":["+Agent"],"memory":{"enabled":false},"extensions":["!*.lua"]}"#,
                )
                .unwrap();
                let catalog = Arc::new(
                    phi_sdk::models::ModelCatalog::load(phi_sdk::models::ModelCatalogOptions {
                        store_path: root.join("store.json"),
                        user_paths: vec![root.join("models.json")],
                        offline: true,
                    })
                    .unwrap(),
                );
                let cli = Arc::new(crate::cli::Cli::parse_from(["phi"]));
                runtime.preparation.enable_subagents(&runtime.sessions);
                let settings_manager = crate::config::SettingsManager::load_for(&root).unwrap();
                let mut settings = settings_manager.settings();
                settings.permission = Some(serde_json::json!({"mode":"allow"}));
                settings.memory = Some(phi_sdk::extension::memory::MemoryConfig {
                    enabled: false,
                    ..Default::default()
                });
                let mut session = crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
                session.working_dir = root.to_string_lossy().into();
                let parent = runtime
                    .sessions
                    .create(
                        &runtime.preparation,
                        session.clone(),
                        crate::runtime::RuntimeBuildOptions {
                            phi: crate::runtime::PhiBuildOptions {
                                cli: &cli,
                                provider: "local",
                                model: "test",
                                runtime_cfg: settings.runtime_config(&catalog),
                                context: phi_sdk::context::load_with_options_for(
                                    false,
                                    None,
                                    vec![root.join(".phi/agents")],
                                    &root,
                                ),
                                agent_options: crate::AgentBuildOptions::default(),
                                hooks: Vec::new(),
                            },
                            instance: {
                                let mut instance = crate::runtime::AgentInstanceBuildOptions::from_session(&session);
                                instance.settings_manager = Some(settings_manager.clone());
                                instance.resource_settings = Some(Arc::new(settings.clone()));
                                instance
                            },
                        },
                        phi_sdk::lifecycle::SessionStartReason::New,
                        true,
                    )
                    .await
                    .unwrap();
                let membership = runtime.sessions.membership.lock().await;
                let run = parent
                    .launch_workflow(
                        runtime.workflows.clone(),
                        WorkflowRequest::parse(
                            "export const meta = {name: 'readiness', description: 'child publication'}; return await agent('inspect', {role: 'probe'});",
                            None,
                        )
                        .await
                        .unwrap(),
                        None,
                        WorkflowLimits::new(1, 1, 1, 4096, 4096).unwrap(),
                        None,
                    )
                    .await
                    .unwrap();
                let parent_path = storage::session_path(&session);
                let directory = parent_path
                    .parent()
                    .unwrap()
                    .join(session.id.as_str())
                    .join("subagents");
                let child = loop {
                    assert_ne!(run.snapshot().status(), WorkflowStatus::Failed, "{:?}", run.snapshot());
                    if let Ok(entries) = std::fs::read_dir(&directory)
                        && let Some(path) = entries
                            .filter_map(Result::ok)
                            .map(|entry| entry.path())
                            .find(|path| {
                                path.extension()
                                    .is_some_and(|extension| extension == "jsonl")
                            })
                        && let Ok(child) = storage::load_session(path.to_str().unwrap())
                    {
                        break child;
                    }
                    tokio::task::yield_now().await;
                };
                let child_id = AgentInstanceId::new(child.id.as_str());
                assert!(runtime.sessions.find(&child_id).unwrap().is_none());
                assert!(
                    parent.session().await.children.is_empty(),
                    "child link published before its Session association was ready"
                );
                assert!(parent.subagents().await.unwrap().is_empty());
                if matches!(journal, ParentJournal::Unwritable) {
                    std::fs::remove_file(&parent_path).unwrap();
                    std::fs::create_dir(&parent_path).unwrap();
                }
                drop(membership);
                match journal {
                    ParentJournal::Writable => {
                        while parent.session().await.children.is_empty() {
                            tokio::task::yield_now().await;
                        }
                        let access = runtime.sessions.session_access(parent.instance().id());
                        let view = access.subagent_view(child.id.as_str()).await.unwrap();
                        assert_eq!(view.session.id, child.id);
                        assert!(access.interaction_sessions().unwrap().iter()
                            .any(|binding| binding.instance().id() == &child_id));
                        run.stop().await.unwrap();
                    }
                    ParentJournal::Unwritable => {
                        let mut observations = run.subscribe();
                        while observations.snapshot().status() != WorkflowStatus::Failed {
                            observations.changed().await.unwrap();
                        }
                        assert!(runtime.sessions.find(&child_id).unwrap().is_none());
                        assert!(runtime.manager.get(&child_id).is_err());
                        assert!(parent.session().await.children.is_empty());
                        std::fs::remove_dir(&parent_path).unwrap();
                    }
                }
                runtime.sessions.shutdown(SessionEndReason::Quit).await.unwrap();
                let saved = storage::load_session_id(session.id.as_str()).unwrap();
                match journal {
                    ParentJournal::Writable => {
                        assert_eq!(saved.children.len(), 1);
                        assert_eq!(saved.children[0].child_session_id, child.id);
                    }
                    ParentJournal::Unwritable => assert!(saved.children.is_empty()),
                }
                assert_eq!(storage::load_session_id(child.id.as_str()).unwrap().id, child.id);
                std::fs::remove_dir_all(root).unwrap();
            }
        })
        .await
        .expect("Workflow child association did not settle");
    }

    #[tokio::test]
    async fn noninteractive_sessions_disable_configured_teams_across_rebuilds() {
        use crate::runtime::assembly::{
            AgentInstanceBuildOptions, PhiBuildOptions, RuntimeBuildOptions,
        };
        use clap::Parser;
        use phi_sdk::agent_manager::{TeamCapability, team_namespace};

        let (root, _, test_runtime) = crate::runtime::preparation::tests::session_test_runtime();
        let catalog = phi_sdk::models::ModelCatalog::load(phi_sdk::models::ModelCatalogOptions {
            store_path: root.join("store.json"),
            user_paths: vec![root.join("models.json")],
            offline: true,
        })
        .unwrap();
        let settings = crate::config::Settings {
            agent: crate::config::AgentConfig {
                team: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let settings_manager = crate::config::SettingsManager::load_for(&root).unwrap();
        for arguments in [vec!["phi", "-p"], vec!["phi", "--rpc"]] {
            let cli = crate::cli::Cli::parse_from(arguments);
            let mut session =
                crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
            session.working_dir = root.to_string_lossy().into();
            let mut instance = AgentInstanceBuildOptions::from_session(&session);
            instance.settings_manager = Some(settings_manager.clone());
            instance.resource_settings = Some(Arc::new(settings.clone()));
            let namespace = crate::config::settings::phi_path()
                .join("teams")
                .join(team_namespace(session.id.as_str()).unwrap());
            let agent = test_runtime
                .sessions
                .create(
                    &test_runtime.preparation,
                    session.clone(),
                    RuntimeBuildOptions {
                        instance,
                        phi: PhiBuildOptions {
                            cli: &cli,
                            provider: "local",
                            model: "test",
                            runtime_cfg: settings.runtime_config(&catalog),
                            context: phi_sdk::context::load_with_options_for(
                                false,
                                None,
                                Vec::new(),
                                &root,
                            ),
                            agent_options: crate::AgentBuildOptions {
                                no_tools: true,
                                ..Default::default()
                            },
                            hooks: Vec::new(),
                        },
                    },
                    phi_sdk::lifecycle::SessionStartReason::New,
                    false,
                )
                .await
                .unwrap();
            assert_eq!(agent.runtime().team_capability, TeamCapability::Disabled);
            assert!(!namespace.exists());
            assert_eq!(
                agent.instance().task_list().unwrap().list_id(),
                session.id.as_str()
            );
            let replacement = crate::runtime::AgentRuntimeAssembler::reassemble(
                &agent.runtime(),
                &agent.session().await,
            )
            .await
            .unwrap();
            assert_eq!(
                replacement.runtime.team_capability,
                TeamCapability::Disabled
            );
            test_runtime
                .sessions
                .stop(
                    agent.instance().id(),
                    phi_sdk::lifecycle::SessionEndReason::Quit,
                )
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn sequential_teams_reject_prefix_collision() {
        use crate::runtime::assembly::{
            AgentInstanceBuildOptions, PhiBuildOptions, RuntimeBuildOptions,
        };
        use clap::Parser;

        let (root, _, runtime) = crate::runtime::preparation::tests::session_test_runtime();
        let catalog = Arc::new(
            phi_sdk::models::ModelCatalog::load(phi_sdk::models::ModelCatalogOptions {
                store_path: root.join("store.json"),
                user_paths: vec![root.join("models.json")],
                offline: true,
            })
            .unwrap(),
        );
        let cli = crate::cli::Cli::parse_from(["phi"]);
        let settings = crate::config::Settings {
            agent: crate::config::AgentConfig {
                team: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let settings_manager = crate::config::SettingsManager::load_for(&root).unwrap();
        let first_id = format!("{}-first", &uuid::Uuid::new_v4().to_string()[..8]);
        let other_id = format!("{}-other", &first_id[..8]);
        for id in [&first_id, &first_id, &other_id] {
            let mut session =
                crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
            session.id = id.clone().into();
            session.working_dir = root.to_string_lossy().into();
            let mut instance = AgentInstanceBuildOptions::from_session(&session);
            instance.settings_manager = Some(settings_manager.clone());
            instance.resource_settings = Some(Arc::new(settings.clone()));
            let result = runtime
                .sessions
                .create(
                    &runtime.preparation,
                    session,
                    RuntimeBuildOptions {
                        instance,
                        phi: PhiBuildOptions {
                            cli: &cli,
                            provider: "local",
                            model: "test",
                            runtime_cfg: settings.runtime_config(&catalog),
                            context: phi_sdk::context::load_with_options_for(
                                false,
                                None,
                                Vec::new(),
                                &root,
                            ),
                            agent_options: crate::AgentBuildOptions {
                                no_tools: true,
                                ..Default::default()
                            },
                            hooks: Vec::new(),
                        },
                    },
                    phi_sdk::lifecycle::SessionStartReason::New,
                    false,
                )
                .await;
            if id == &other_id {
                assert!(
                    result.is_err(),
                    "another Session adopted retained Tasks through a shortened namespace"
                );
                assert!(matches!(
                    runtime.manager.get(&AgentInstanceId::new(id.as_str())),
                    Err(phi_sdk::agent_manager::AgentManagerError::Unknown { .. })
                ));
                break;
            }
            let agent = result.unwrap();
            let namespace = phi_sdk::agent_manager::team_namespace(id).unwrap();
            let tasks = crate::config::settings::phi_path()
                .join("tasks")
                .join(&namespace);
            std::fs::create_dir_all(&tasks).unwrap();
            std::fs::write(tasks.join("1.json"), r#"{"id":"1","subject":"Private work","description":"Keep","status":"pending","blocked_by":[]}"#).unwrap();
            assert_eq!(
                agent
                    .instance()
                    .observe_tasks()
                    .await
                    .unwrap()
                    .unwrap()
                    .tasks
                    .len(),
                1
            );
            runtime
                .sessions
                .stop(
                    agent.instance().id(),
                    phi_sdk::lifecycle::SessionEndReason::Quit,
                )
                .await
                .unwrap();
            assert!(
                !crate::config::settings::phi_path()
                    .join("teams")
                    .join(namespace)
                    .exists()
            );
        }
    }

    #[tokio::test]
    async fn team_startup_precedes_ready_access_and_preserves_existing_records() {
        use crate::runtime::assembly::{
            AgentInstanceBuildOptions, PhiBuildOptions, RuntimeBuildOptions,
        };
        use clap::Parser;
        use phi_sdk::agent_manager::{TeamCapability, team_namespace};
        let (root, _, test_runtime) = crate::runtime::preparation::tests::session_test_runtime();
        let catalog = Arc::new(
            phi_sdk::models::ModelCatalog::load(phi_sdk::models::ModelCatalogOptions {
                store_path: root.join("store.json"),
                user_paths: vec![root.join("models.json")],
                offline: true,
            })
            .unwrap(),
        );
        let cli = crate::cli::Cli::parse_from(["phi"]);
        for capability in [TeamCapability::Disabled, TeamCapability::Enabled] {
            let mut session =
                crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
            session.working_dir = root.to_string_lossy().into();
            let namespace = crate::config::settings::phi_path()
                .join("teams")
                .join(team_namespace(session.id.as_str()).unwrap());
            let tasks = crate::config::settings::phi_path()
                .join("tasks")
                .join(session.id.as_str());
            std::fs::create_dir_all(&tasks).unwrap();
            std::fs::write(tasks.join("unrelated"), "keep").unwrap();
            let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            for collision in [true, false] {
                if collision && capability == TeamCapability::Enabled {
                    std::fs::create_dir_all(&namespace).unwrap();
                    std::fs::write(namespace.join("foreign"), "keep").unwrap();
                }
                let settings = crate::config::Settings {
                    agent: crate::config::AgentConfig {
                        team: Some(capability == TeamCapability::Enabled),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let settings_manager = crate::config::SettingsManager::load_for(&root).unwrap();
                let mut instance = AgentInstanceBuildOptions::from_session(&session);
                instance.settings_manager = Some(settings_manager);
                instance.resource_settings = Some(Arc::new(settings.clone()));
                let hook_namespace = namespace.clone();
                let observed = started.clone();
                let options = RuntimeBuildOptions {
                    instance,
                    phi: PhiBuildOptions {
                        cli: &cli,
                        provider: "local",
                        model: "test",
                        runtime_cfg: settings.runtime_config(&catalog),
                        context: phi_sdk::context::load_with_options_for(
                            false,
                            None,
                            Vec::new(),
                            &root,
                        ),
                        agent_options: crate::AgentBuildOptions {
                            no_tools: true,
                            ..Default::default()
                        },
                        hooks: vec![phi_sdk::hooks::Hook::session_start(move |_| {
                            assert_eq!(
                                hook_namespace.join("config.json").is_file(),
                                capability == TeamCapability::Enabled
                            );
                            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            async { Ok(Vec::new()) }
                        })],
                    },
                };
                let result = test_runtime
                    .sessions
                    .create(
                        &test_runtime.preparation,
                        session.clone(),
                        options,
                        phi_sdk::lifecycle::SessionStartReason::New,
                        false,
                    )
                    .await;
                if collision && capability == TeamCapability::Enabled {
                    assert!(result.is_err());
                    assert!(test_runtime.manager.list().unwrap().is_empty());
                    assert!(!test_runtime.sessions.has_associations().unwrap());
                    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);
                    assert_eq!(
                        std::fs::read_to_string(namespace.join("foreign")).unwrap(),
                        "keep"
                    );
                    std::fs::remove_file(namespace.join("foreign")).unwrap();
                    std::fs::remove_dir(&namespace).unwrap();
                    continue;
                }
                let agent = result.unwrap();
                let expected = if capability == TeamCapability::Enabled {
                    team_namespace(session.id.as_str()).unwrap()
                } else {
                    session.id.to_string()
                };
                assert_eq!(agent.instance().task_list().unwrap().list_id(), expected);
                assert_eq!(
                    agent.session().await.task_list_id.as_deref(),
                    Some(expected.as_str())
                );
                assert_eq!(test_runtime.manager.list().unwrap().len(), 1);
                assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);
                let replacement = crate::runtime::AgentRuntimeAssembler::reassemble(
                    &agent.runtime(),
                    &agent.session().await,
                )
                .await
                .unwrap();
                assert_eq!(replacement.runtime.team_capability, capability);
                assert_eq!(
                    replacement.instance.task_list(),
                    agent.instance().task_list()
                );
                test_runtime
                    .sessions
                    .stop(
                        agent.instance().id(),
                        phi_sdk::lifecycle::SessionEndReason::Quit,
                    )
                    .await
                    .unwrap();
                assert!(!namespace.exists());
                assert_eq!(
                    std::fs::read_to_string(tasks.join("unrelated")).unwrap(),
                    "keep"
                );
                break;
            }
            std::fs::remove_dir_all(tasks).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn persistence_owner_finalizes_without_fixture_and_releases_session_lock() {
        let (root, policy, test_runtime) =
            crate::runtime::preparation::tests::session_test_runtime();
        let mut session =
            crate::session::new("local", "test", 128_000, &std::env::current_dir().unwrap());
        session.working_dir = root.to_string_lossy().into();
        let binding = Box::pin(
            {
                policy.install(&test_runtime.preparation);
                crate::runtime::session::SessionActivation::new(
                    test_runtime.sessions.clone(),
                    test_runtime.preparation.clone(),
                )
                .unwrap()
            }
            .start_session(session, true),
        )
        .await
        .unwrap();
        let instance = binding.instance();
        let id = instance.id().clone();
        let access = test_runtime.sessions.session_access(&id);
        let path = storage::session_path(&binding.session().await);
        assert!(storage::lock_session_path(&path).is_err());
        assert!(test_runtime.sessions.delete_session(id.as_str()).is_err());
        let weak_runtime = Arc::downgrade(&test_runtime);
        drop(test_runtime);
        assert!(weak_runtime.upgrade().is_none());
        assert!(Arc::ptr_eq(&access.binding().unwrap(), &binding));
        assert!(access.pending_interactions().unwrap().is_empty());
        assert!(access.subagent_view("unknown-task").await.is_err());
        access
            .binding()
            .unwrap()
            .reset_context(Some("retained history".into()))
            .await
            .unwrap();

        access.checkpoint().await.unwrap();
        instance.stop().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while access.associations.find(&id).unwrap().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(access.binding().is_err());
        assert!(access.pending_interactions().unwrap().is_empty());
        assert!(access.checkpoint().await.is_err());
        assert!(access.subagent_view("unknown-task").await.is_err());
        let saved = storage::load_session_checkpoint(id.as_str()).unwrap();
        assert_eq!(saved.id, id.as_str());
        assert_eq!(
            serde_json::to_value(&saved.transcript).unwrap(),
            serde_json::to_value(instance.transcript().await.unwrap()).unwrap(),
        );
        drop(storage::lock_session_path(&path).unwrap());
        access.associations.delete_session(id.as_str()).unwrap();
        assert!(!path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}

fn ensure_master_candidate(
    session: &mut Session,
    prepared: &PreparedAgentRuntime,
) -> anyhow::Result<()> {
    ensure_master_session(session)?;
    anyhow::ensure!(
        prepared.instance.id() == session.id.as_str(),
        "prepared Agent Instance `{}` does not match Session `{}`",
        prepared.instance.id(),
        session.id
    );
    session.bind_task_list(prepared.instance.task_list())?;
    Ok(())
}

fn ensure_attachable(agent_session: &AgentSession) -> anyhow::Result<()> {
    let handle = agent_session.instance();
    let closing = handle.subscribe_finalization().is_some_and(|status| {
        !matches!(
            *status.borrow(),
            phi_sdk::agent_manager::AgentFinalizationStatus::Open
        )
    });
    anyhow::ensure!(
        !closing && handle.snapshot().status != AgentInstanceStatus::Stopped,
        "associated agent `{}` is stopped; retry stop to finish saving its Session",
        handle.id()
    );
    Ok(())
}

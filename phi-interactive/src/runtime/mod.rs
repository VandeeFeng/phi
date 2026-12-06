//! Application runtime preparation, Session associations and canonical persistence.
//! Execution and delegation remain SDK-owned; modes select concrete capabilities.

mod assembly;
mod gateway;
pub(crate) use gateway::gateway_host;
mod mcp;
pub(crate) mod preparation;
pub(crate) mod selection;
pub(crate) mod session;
mod subagents;
#[cfg(test)]
mod tests;
mod workspace;

use assembly::ExtensionLoadMode;
pub(crate) use assembly::{
    AgentBuildOptions, AgentInstanceBuildOptions, AgentRuntimeAssembler, PhiBuildOptions,
    PreparedAgentRuntime, RuntimeBuildOptions, RuntimeResources, SessionRuntime,
};
pub(crate) use mcp::{McpReconnectResult, McpServerView};
#[cfg(test)]
pub(crate) use preparation::tests::TestConfiguration;
#[cfg(test)]
pub(crate) use session::AgentSessionSnapshot;
#[cfg(test)]
pub(crate) use session::lifecycle::ActiveSessionDeletion;
pub(crate) use session::lifecycle::{SessionAccess, SessionBindings};
pub(crate) use session::manager::{SavedSessionLocator, SessionManager};
pub(crate) use session::{AgentSessionRecovery, RuntimeDeclarations, RuntimeView};
pub(crate) use subagents::SubagentView;
#[cfg(test)]
pub(crate) use tests::TestRuntime;
pub(crate) use workspace::WorkspaceView;

pub(crate) mod attachment;

use crate::session::Session;
use std::sync::{Arc, OnceLock, RwLock};
use subagents::ChildRuntimePolicy;

fn ensure_master_session(session: &Session) -> anyhow::Result<()> {
    anyhow::ensure!(
        !session.is_delegated(),
        "resuming a delegated Session requires explicit validated execution configuration; read its saved history or attach to its live Agent instead"
    );
    session.validate_storage()
}

#[derive(Clone, Copy)]
pub(crate) enum ModelRequirement {
    Required,
    AllowUnselected,
}

impl ModelRequirement {
    fn inherit(runtime: &SessionRuntime) -> Self {
        if runtime.model_descriptor().is_none() {
            Self::AllowUnselected
        } else {
            Self::Required
        }
    }

    fn allows_unselected(self, model: &str) -> bool {
        matches!(self, Self::AllowUnselected) && model.is_empty()
    }
}

pub(crate) struct RuntimePreparation {
    configuration: OnceLock<Arc<self::preparation::RuntimeConfiguration>>,
    runtime_assembler: RwLock<Arc<AgentRuntimeAssembler>>,
    child_policy: RwLock<Option<ChildRuntimePolicy>>,
}

impl RuntimePreparation {
    pub(crate) fn enable_subagents(&self, sessions: &Arc<SessionBindings>) {
        self.set_child_policy(ChildRuntimePolicy {
            sessions: Arc::downgrade(sessions),
        });
    }

    pub(crate) fn new(assembler: AgentRuntimeAssembler) -> Arc<Self> {
        Arc::new(Self {
            configuration: OnceLock::new(),
            runtime_assembler: RwLock::new(Arc::new(assembler)),
            child_policy: RwLock::new(None),
        })
    }

    fn initialize_configuration(
        &self,
        configuration: Arc<self::preparation::RuntimeConfiguration>,
    ) -> &Arc<self::preparation::RuntimeConfiguration> {
        self.configuration.get_or_init(|| configuration)
    }

    fn configuration(&self) -> anyhow::Result<&Arc<self::preparation::RuntimeConfiguration>> {
        self.configuration
            .get()
            .ok_or_else(|| anyhow::anyhow!("runtime preparation is not initialized"))
    }

    fn set_child_policy(&self, policy: ChildRuntimePolicy) {
        *self
            .child_policy
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(policy);
    }

    fn with_child_preparation<'a>(
        &self,
        mut options: RuntimeBuildOptions<'a>,
    ) -> RuntimeBuildOptions<'a> {
        let policy = self
            .child_policy
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(policy) = policy.as_ref() {
            options.instance.subagent_preparation = Some(Arc::new(policy.clone()));
        }
        options
    }

    async fn prepare_initial(
        &self,
        options: RuntimeBuildOptions<'_>,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        let assembler = self.runtime_assembler()?;
        Box::pin(assembler.assemble(
            self.with_child_preparation(options),
            ExtensionLoadMode::PreferStartup,
        ))
        .await
    }

    async fn prepare(
        &self,
        options: RuntimeBuildOptions<'_>,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        let assembler = self.runtime_assembler()?;
        Box::pin(assembler.assemble(
            self.with_child_preparation(options),
            ExtensionLoadMode::Recapture,
        ))
        .await
    }

    async fn reload(
        &self,
        access: &SessionAccess,
        session: Session,
        prepared: PreparedAgentRuntime,
        expected_generation: Option<&str>,
    ) -> anyhow::Result<self::session::RuntimeView> {
        let assembler = AgentRuntimeAssembler::new(prepared.runtime.resources.clone());
        let reload_resources = prepared.runtime.sdk_resources();
        let agent_session = access.binding()?;
        let previous_resources = agent_session.runtime().sdk_resources();
        let snapshot = agent_session
            .replace_runtime_if_generation(prepared, session, None, true, expected_generation)
            .await?;
        previous_resources
            .session_ended(phi_sdk::lifecycle::SessionEndReason::Reload, None)
            .await;
        reload_resources
            .session_started(phi_sdk::lifecycle::SessionStartReason::Reload, None)
            .await;
        *self
            .runtime_assembler
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(assembler);
        access.retain_notices(&previous_resources)?;
        Ok(snapshot)
    }

    fn runtime_assembler(&self) -> anyhow::Result<Arc<AgentRuntimeAssembler>> {
        Ok(self
            .runtime_assembler
            .read()
            .map_err(|_| anyhow::anyhow!("runtime assembler is unavailable"))?
            .clone())
    }
}

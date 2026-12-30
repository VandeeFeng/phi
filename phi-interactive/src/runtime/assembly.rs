//! Assemble complete Agent runtime candidates without accepting them.

use std::sync::Arc;

use phi_sdk::config::RuntimeConfig;
use phi_sdk::context::ContextFiles;
use phi_sdk::extension::{ExtensionHookPolicy, ExtensionRuntime, ExtensionSources};
use phi_sdk::lifecycle::ResourcesDiscoverReason;
use phi_sdk::models::ModelCatalog;
use phi_sdk::permission::PermissionConfig;
use phi_sdk::sandbox::Sandbox;
use phi_sdk::transcript::Transcript;
use phi_sdk::{AgentInstanceCandidate, Phi, PhiRuntimeServices};

use crate::cli::Cli;
use crate::config::{HookTrust, Settings, SettingsManager};
use crate::session::Session;

use super::ModelRequirement;
use super::subagents::ChildRuntimePolicy;

pub(super) fn require_agent<'a>(
    context: &'a ContextFiles,
    name: &str,
) -> anyhow::Result<&'a phi_sdk::agents::AgentDefinition> {
    context.agent_definition(name).ok_or_else(|| {
        let mut message = format!("unknown or invalid agent {name:?}");
        for diagnostic in context.agent_diagnostics() {
            message.push('\n');
            message.push_str(&crate::resources::format_diagnostic(
                "Agent",
                &diagnostic.path,
                &diagnostic.message,
            ));
        }
        anyhow::anyhow!(message)
    })
}

pub(crate) struct AgentInstanceBuildOptions {
    pub(crate) transcript: Transcript,
    working_dir: std::path::PathBuf,
    delegated_child: bool,
    startup_agent: Option<Arc<phi_sdk::agents::AgentDefinition>>,
    pub(super) check_startup_agent: bool,
    team_capability: phi_sdk::agent_manager::TeamCapability,
    task_list_id: Option<String>,
    task_list: Option<Option<phi_sdk::tasks::TaskListBinding>>,
    permission_allowlist: Vec<(String, String)>,
    pub(super) model_descriptor: Option<phi_sdk::models::ModelDescriptor>,
    pub(super) model_requirement: ModelRequirement,
    pub(super) resource_settings: Option<Arc<Settings>>,
    pub(super) settings_manager: Option<crate::config::SettingsManager>,
    pub(super) resource_policy: Option<Arc<crate::resources::ResourcePolicy>>,
    pub(super) subagent_preparation: Option<Arc<dyn phi_sdk::agents::SubagentPreparation>>,
}

impl AgentInstanceBuildOptions {
    pub(crate) fn from_session(session: &Session) -> Self {
        Self::with_transcript(session, session.transcript.clone())
    }

    pub(crate) fn with_transcript(session: &Session, transcript: Transcript) -> Self {
        Self {
            transcript,
            working_dir: session.working_dir.as_str().into(),
            delegated_child: session.is_delegated(),
            startup_agent: session.startup_agent.clone(),
            check_startup_agent: false,
            team_capability: Default::default(),
            task_list_id: session.task_list_id.as_ref().map(ToString::to_string),
            task_list: None,
            permission_allowlist: Self::permission_allowlist(session),
            model_descriptor: None,
            model_requirement: ModelRequirement::Required,
            resource_settings: None,
            settings_manager: None,
            resource_policy: None,
            subagent_preparation: None,
        }
    }

    pub(super) fn for_child(
        session: &Session,
        task_list: Option<phi_sdk::tasks::TaskListBinding>,
    ) -> Self {
        Self {
            delegated_child: true,
            task_list: Some(task_list),
            ..Self::from_session(session)
        }
    }

    fn resolve_task_list(
        &self,
        capability: phi_sdk::agent_manager::TeamCapability,
    ) -> anyhow::Result<Option<phi_sdk::tasks::TaskListBinding>> {
        if let Some(binding) = &self.task_list {
            anyhow::ensure!(
                self.task_list_id.as_deref().is_none_or(|id| binding
                    .as_ref()
                    .is_some_and(|binding| binding.list_id() == id)),
                "Session conflicts with explicit task list binding"
            );
            return Ok(binding.clone());
        }
        if self.delegated_child && self.task_list_id.is_none() {
            return Ok(None);
        }
        let list_id = match &self.task_list_id {
            Some(id) => id.clone(),
            None if !self.delegated_child
                && capability == phi_sdk::agent_manager::TeamCapability::Enabled =>
            {
                phi_sdk::agent_manager::team_namespace(self.transcript.id.as_str())?
            }
            None => self.transcript.id.to_string(),
        };
        let root = std::path::absolute(crate::config::settings::phi_path().join("tasks"))?;
        Ok(Some(phi_sdk::tasks::TaskListBinding::new(root, list_id)?))
    }

    fn permission_allowlist(session: &Session) -> Vec<(String, String)> {
        session
            .permission_allowlist
            .iter()
            .map(|entry| (entry.tool.clone(), entry.pattern.clone()))
            .collect()
    }
}

#[derive(Clone, Default)]
pub(crate) struct AgentBuildOptions {
    pub(crate) no_tools: bool,
    pub(crate) workflow: bool,
    pub(crate) codemode: Option<phi_sdk::config::CodemodeConfig>,
    pub(crate) max_tokens: Option<u64>,
    pub(crate) temperature: Option<f64>,
}

impl AgentBuildOptions {
    pub(crate) fn from_cli(cli: &Cli, settings: &Settings) -> Self {
        Self {
            no_tools: cli.resolve_no_tools(settings),
            workflow: cli.workflow || settings.agent.workflow.unwrap_or(false),
            codemode: cli.codemode.then(|| phi_sdk::config::CodemodeConfig {
                enabled: true,
                ..settings.codemode.clone().unwrap_or_default()
            }),
            max_tokens: cli.resolve_max_tokens(settings),
            temperature: cli.temperature.map(|temp| temp.clamp(0.0, 2.0)),
        }
    }
}

pub(crate) struct PhiBuildOptions<'a> {
    pub(crate) cli: &'a Cli,
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
    pub(crate) runtime_cfg: RuntimeConfig,
    pub(crate) context: ContextFiles,
    pub(crate) agent_options: AgentBuildOptions,
    pub(crate) hooks: Vec<phi_sdk::hooks::Hook>,
}

pub(crate) struct RuntimeBuildOptions<'a> {
    pub(crate) phi: PhiBuildOptions<'a>,
    pub(crate) instance: AgentInstanceBuildOptions,
}

#[derive(Clone, Copy)]
pub(super) enum ExtensionLoadMode {
    // Reuse the startup snapshot only when extension paths still match.
    PreferStartup,
    Recapture,
}

#[derive(Clone)]
pub(crate) struct RuntimeResources {
    sdk: PhiRuntimeServices,
    pub(super) extensions: Arc<ExtensionRuntime>,
    extension_paths: Vec<std::path::PathBuf>,
    extension_sources: ExtensionSources,
    resource_policy: Arc<crate::resources::ResourcePolicy>,
    extension_load_failed: bool,
    model_catalog: Arc<phi_sdk::models::ModelCatalog>,
    pub(super) sandbox: Sandbox,
    mcp_manager: Option<phi_sdk::extension::mcp::McpClientManager>,
}

pub(super) type McpContractSnapshot = (
    phi_sdk::extension::mcp::McpClientManager,
    phi_sdk::extension::mcp::McpToolContracts,
);

enum McpContractSource {
    Capture,
    Snapshot(Option<McpContractSnapshot>),
}

pub(crate) struct PreparedAgentRuntime {
    pub(super) instance: AgentInstanceCandidate,
    pub(super) runtime: SessionRuntime,
}

#[derive(Clone)]
pub(crate) struct SessionRuntime {
    generation_id: String,
    pub(super) workflow_tool: super::session::WorkflowTool,
    workflow_requested: bool,
    workflow_enabled: bool,
    pub(super) thinking_level: Option<String>,
    pub(super) supported_thinking_levels: Vec<phi_sdk::models::ThinkingLevel>,
    pub(super) resolved_thinking_level: Option<phi_sdk::models::ThinkingLevel>,
    prompts: Arc<crate::resources::prompts::PromptResources>,
    memory: phi_sdk::extension::memory::MemoryConfig,
    pub(super) agent_diagnostics: Vec<String>,
    pub(super) compact_enabled: bool,
    pub(super) auto_compact_window: Option<u64>,
    background_required: bool,
    pub(super) team_capability: phi_sdk::agent_manager::TeamCapability,
    phi: Phi,
    sdk_resources: phi_sdk::agent_instance::AgentRuntimeResources,
    build_inputs: Arc<RuntimeBuildInputs>,
    source_settings: Option<Arc<Settings>>,
    settings_manager: Option<crate::config::SettingsManager>,
    mcp_snapshot: Option<McpContractSnapshot>,
    pub(super) resources: RuntimeResources,
}

#[derive(Clone)]
struct RuntimeBuildInputs {
    cli: Arc<Cli>,
    runtime_cfg: RuntimeConfig,
    context: ContextFiles,
    workflow: bool,
    hooks: Vec<phi_sdk::hooks::Hook>,
    subagent_preparation: Option<Arc<dyn phi_sdk::agents::SubagentPreparation>>,
}

impl PreparedAgentRuntime {
    pub(crate) fn into_parts(self) -> (AgentInstanceCandidate, SessionRuntime) {
        (self.instance, self.runtime)
    }
}

impl SessionRuntime {
    pub(super) fn settings_manager(&self) -> anyhow::Result<&crate::config::SettingsManager> {
        self.settings_manager
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Agent runtime has no settings manager"))
    }

    pub(super) fn source_settings(&self) -> Option<Arc<Settings>> {
        self.source_settings.clone()
    }

    pub(super) fn resource_policy(&self) -> Arc<crate::resources::ResourcePolicy> {
        self.resources.resource_policy.clone()
    }

    pub(super) fn model_catalog(&self) -> Arc<phi_sdk::models::ModelCatalog> {
        self.resources.model_catalog.clone()
    }

    pub(super) fn model_descriptor(&self) -> Option<&phi_sdk::models::ModelDescriptor> {
        self.phi.selected_model()
    }

    fn retained_model(&self, session: &Session) -> Option<phi_sdk::models::ModelDescriptor> {
        let model = self.model_descriptor()?;
        (model.provider == session.provider.as_str() && model.id == session.model.as_str())
            .then(|| model.clone())
    }

    pub(super) fn runtime_config(&self) -> RuntimeConfig {
        self.build_inputs.runtime_cfg.clone()
    }

    pub(super) fn skill_index_section(&self) -> Option<String> {
        self.prompts.skill_index_section()
    }

    pub(crate) fn expand_prompt(
        &self,
        display: &str,
    ) -> anyhow::Result<crate::resources::prompts::PromptExpandResult> {
        self.prompts.expand(display).map_err(anyhow::Error::msg)
    }

    pub(crate) fn commands(&self) -> Vec<crate::commands::SlashCommand> {
        let settings = Settings {
            extensions: Some(
                self.build_inputs
                    .runtime_cfg
                    .extensions
                    .disabled
                    .iter()
                    .map(|extension| format!("-{}", extension.path()))
                    .collect(),
            ),
            memory: Some(self.memory_config()),
            switches: self
                .source_settings
                .as_ref()
                .and_then(|settings| settings.switches.clone()),
            mcp_servers: self
                .source_settings
                .as_ref()
                .and_then(|settings| settings.mcp_servers.clone()),
            agent: self
                .source_settings
                .as_ref()
                .map(|settings| settings.agent.clone())
                .unwrap_or_default(),
            ..Default::default()
        };
        let extensions = self.extensions();
        crate::commands::CommandRegistry::new(extensions.adapter_declarations().commands())
            .declarations(self.prompts.commands(), &settings)
    }

    pub(crate) fn prompt_diagnostics(&self) -> Vec<crate::resources::ResourceDiagnostic> {
        self.prompts.diagnostics()
    }

    pub(crate) fn memory_config(&self) -> phi_sdk::extension::memory::MemoryConfig {
        self.memory.clone()
    }

    pub(super) fn workflow_requested(&self) -> bool {
        self.workflow_requested
    }

    pub(super) fn workflow_enabled(&self) -> bool {
        self.workflow_enabled
    }

    pub(crate) fn background_required(&self) -> bool {
        self.background_required
    }

    pub(crate) fn generation_id(&self) -> &str {
        &self.generation_id
    }

    pub(crate) fn phi(&self) -> &Phi {
        &self.phi
    }

    pub(super) fn sdk_resources(&self) -> phi_sdk::agent_instance::AgentRuntimeResources {
        self.sdk_resources.clone()
    }

    pub(super) async fn end_session_hooks(
        &self,
        reason: phi_sdk::lifecycle::SessionEndReason,
        related_session: Option<&str>,
    ) {
        if self.build_inputs.cli.print {
            self.sdk_resources.cancel_background_hooks().await;
        }
        self.sdk_resources
            .session_ended(reason, related_session)
            .await;
    }

    pub(crate) fn extensions(&self) -> Arc<ExtensionRuntime> {
        self.resources.extensions.clone()
    }

    pub(crate) fn sandbox(&self) -> Sandbox {
        self.resources.sandbox.clone()
    }

    #[cfg(test)]
    pub(crate) async fn probe_effect_permission(
        &self,
        effect: &phi_sdk::extension::ExtensionEffect,
    ) -> anyhow::Result<()> {
        use futures_util::FutureExt;
        self.extensions()
            .authorize_effect(effect)
            .now_or_never()
            .unwrap_or_else(|| Err(anyhow::anyhow!("permission requires interaction")))
    }

    pub(crate) fn mcp_manager(&self) -> Option<phi_sdk::extension::mcp::McpClientManager> {
        self.resources.mcp_manager.clone()
    }

    pub(super) fn mcp_contracts(&self) -> Option<&phi_sdk::extension::mcp::McpToolContracts> {
        self.mcp_snapshot.as_ref().map(|(_, contracts)| contracts)
    }

    #[cfg(test)]
    pub(crate) fn allow_session_tools(&self, tools: &[(String, String)]) {
        for (tool, pattern) in tools {
            self.sdk_resources.allow_session_tool(tool.clone(), pattern);
        }
    }
}

impl RuntimeResources {
    #[cfg(test)]
    pub(crate) fn new(
        sdk: PhiRuntimeServices,
        extensions: Arc<ExtensionRuntime>,
        model_catalog: Arc<phi_sdk::models::ModelCatalog>,
        sandbox: Sandbox,
    ) -> Self {
        let working_dir = std::env::current_dir().unwrap_or_default();
        Self::new_for(sdk, extensions, model_catalog, sandbox, &working_dir)
    }

    #[cfg(test)]
    pub(crate) fn new_for(
        sdk: PhiRuntimeServices,
        extensions: Arc<ExtensionRuntime>,
        model_catalog: Arc<phi_sdk::models::ModelCatalog>,
        sandbox: Sandbox,
        working_dir: &std::path::Path,
    ) -> Self {
        let policy = Arc::new(
            crate::resources::ResourcePolicy::from_settings(
                working_dir,
                Default::default(),
                Default::default(),
            )
            .unwrap(),
        );
        let extension_paths = policy.extension_paths();
        Self::with_policy(
            sdk,
            extensions,
            model_catalog,
            sandbox,
            policy,
            extension_paths,
        )
    }

    fn with_policy(
        sdk: PhiRuntimeServices,
        extensions: Arc<ExtensionRuntime>,
        model_catalog: Arc<phi_sdk::models::ModelCatalog>,
        sandbox: Sandbox,
        resource_policy: Arc<crate::resources::ResourcePolicy>,
        extension_paths: Vec<std::path::PathBuf>,
    ) -> Self {
        let extension_sources = extensions.sources();
        Self {
            sdk: sdk.sandbox(sandbox.clone()),
            extensions,
            extension_paths,
            extension_sources,
            resource_policy,
            extension_load_failed: false,
            model_catalog,
            sandbox,
            mcp_manager: None,
        }
    }

    fn capture_extensions(mut self) -> anyhow::Result<Self> {
        self.extension_sources = ExtensionSources::capture(self.extension_paths.clone())?;
        self.extension_load_failed = false;
        Ok(self)
    }

    #[cfg(test)]
    pub(crate) fn extension_load_failed(mut self, failed: bool) -> Self {
        self.extension_load_failed = failed;
        self
    }

    #[cfg(test)]
    pub(super) fn extension_paths(mut self, paths: Vec<std::path::PathBuf>) -> Self {
        self.extension_sources = ExtensionSources::capture(paths.clone()).unwrap();
        self.extension_paths = paths;
        self
    }

    pub(crate) fn create_mcp_manager(
        &self,
        cli: &Cli,
        settings: &Settings,
    ) -> anyhow::Result<Option<phi_sdk::extension::mcp::McpClientManager>> {
        let Some(servers) = settings
            .mcp_servers
            .as_ref()
            .filter(|_| settings.mcp_enabled())
        else {
            return Ok(None);
        };
        Ok(Some(
            phi_sdk::extension::mcp::McpClientManager::load_with_settings(
                servers,
                settings.mcp_settings.clone().unwrap_or_default(),
            )?
            .with_execution_environment(
                self.sandbox.clone(),
                crate::security::mcp_transport_policy(cli),
            ),
        ))
    }

    pub(super) async fn with_started_mcp(
        self,
        cli: &Cli,
        settings: &Settings,
    ) -> anyhow::Result<Self> {
        let manager = self.create_mcp_manager(cli, settings)?;
        if let Some(manager) = &manager {
            manager.start().await;
        }
        Ok(self.mcp_manager(manager))
    }

    pub(crate) fn mcp_manager(
        mut self,
        manager: Option<phi_sdk::extension::mcp::McpClientManager>,
    ) -> Self {
        let manager = manager.map(|manager| manager.with_sandbox(self.sandbox.clone()));
        if let Some(manager) = manager.clone() {
            self.sdk = self.sdk.mcp_manager(manager);
        }
        self.mcp_manager = manager;
        self
    }

    fn isolated_session(&self, allowlist: &[(String, String)]) -> Self {
        let sdk = self.sdk.isolated_session();
        sdk.sync_session_permissions(allowlist);
        Self {
            sdk,
            ..self.clone()
        }
    }
}

#[derive(Clone)]
pub(crate) struct AgentRuntimeAssembler {
    defaults: RuntimeResources,
}

impl AgentRuntimeAssembler {
    pub(crate) async fn startup_resources(
        cli: &Cli,
        settings: &Settings,
        settings_manager: &SettingsManager,
        catalog: Arc<ModelCatalog>,
        working_dir: &std::path::Path,
        hook_trust: Option<HookTrust>,
    ) -> anyhow::Result<(RuntimeResources, Vec<String>)> {
        let mut resources = Self::resource_defaults_with_policy(
            cli,
            settings,
            catalog,
            working_dir,
            settings_manager.resource_policy_for(working_dir)?,
        )?;
        let hook_policy = match hook_trust {
            Some(HookTrust::Disabled) => ExtensionHookPolicy::Disabled,
            _ => ExtensionHookPolicy::Enabled,
        };
        let mut warnings = Vec::new();
        match ExtensionRuntime::try_load_with_paths_and_services(
            resources.extension_paths.clone(),
            Self::extension_runtime_services(&resources.sdk, resources.sandbox.clone())
                .hook_policy(hook_policy),
        ) {
            Ok(extensions) => {
                resources.extension_sources = extensions.sources();
                resources.extensions = Arc::new(extensions);
            }
            Err(error) => {
                resources.extension_load_failed = true;
                warnings.push(format!("phi extension load failed: {error}"));
            }
        }
        Self::validate_hook_trust(
            working_dir,
            hook_trust,
            cli,
            Some(settings),
            &resources.extensions,
        )?;
        resources
            .extensions
            .discover_resources_for(ResourcesDiscoverReason::Startup, working_dir)
            .await;
        warnings.extend(
            crate::resources::prompts::skills::initialize_builtin_links(
                &phi_sdk::extension::builtin_skills(&RuntimeConfig::from(settings)),
            )
            .into_iter()
            .map(|diagnostic| {
                crate::resources::format_diagnostic(
                    "Skill conflicts",
                    &diagnostic.path,
                    &diagnostic.message,
                )
            }),
        );
        Ok((resources, warnings))
    }

    fn validate_hook_trust(
        working_dir: &std::path::Path,
        trust: Option<HookTrust>,
        cli: &Cli,
        settings: Option<&Settings>,
        extensions: &ExtensionRuntime,
    ) -> anyhow::Result<()> {
        if !cli.print
            && trust.is_none()
            && (settings
                .and_then(|settings| settings.hooks.as_ref())
                .is_some_and(|hooks| !hooks.is_empty())
                || extensions.has_process_hooks())
        {
            anyhow::bail!(
                "workspace Hook trust is missing; start phi interactively in {} first",
                working_dir.display()
            );
        }
        Ok(())
    }

    pub(crate) fn new(defaults: RuntimeResources) -> Self {
        Self { defaults }
    }

    fn extension_runtime_services(
        runtime_services: &PhiRuntimeServices,
        sandbox: Sandbox,
    ) -> phi_sdk::extension::ExtensionRuntimeServices {
        let sandboxed = sandbox.is_enabled();
        let runner = phi_sdk::extension::LocalExtensionProcessRunner::new(sandbox);
        runtime_services.extension_runtime_services(
            Arc::new(runner),
            phi_sdk::extension::ExtensionProcessPolicy::default()
                .trust_root(crate::config::settings::phi_path()),
            sandboxed,
        )
    }

    #[cfg(test)]
    pub(crate) fn resources_for(
        cli: &Cli,
        settings: &Settings,
        settings_manager: &crate::config::SettingsManager,
        catalog: Arc<phi_sdk::models::ModelCatalog>,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<RuntimeResources> {
        Ok(
            Self::resource_defaults_for(cli, settings, settings_manager, catalog, working_dir)?
                .capture_extensions()?
                .isolated_session(&[]),
        )
    }

    #[cfg(test)]
    pub(super) fn resource_defaults_for(
        cli: &Cli,
        settings: &Settings,
        settings_manager: &crate::config::SettingsManager,
        catalog: Arc<phi_sdk::models::ModelCatalog>,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<RuntimeResources> {
        let policy = settings_manager.resource_policy_for(working_dir)?;
        Self::resource_defaults_with_policy(cli, settings, catalog, working_dir, policy)
    }

    pub(super) fn resource_defaults_with_policy(
        cli: &Cli,
        settings: &Settings,
        catalog: Arc<phi_sdk::models::ModelCatalog>,
        working_dir: &std::path::Path,
        policy: Arc<crate::resources::ResourcePolicy>,
    ) -> anyhow::Result<RuntimeResources> {
        let sandbox = crate::security::execution_sandbox(cli, settings, working_dir)?;
        let services =
            Self::permission_services(cli, settings, working_dir)?.model_catalog(catalog.clone());
        let extension_paths = policy.extension_paths();
        Ok(RuntimeResources::with_policy(
            services,
            Arc::new(ExtensionRuntime::load()),
            catalog,
            sandbox,
            policy,
            extension_paths,
        ))
    }

    fn permission_services(
        cli: &Cli,
        settings: &Settings,
        working_dir: &std::path::Path,
    ) -> anyhow::Result<PhiRuntimeServices> {
        let mut permission_config = settings
            .permission
            .clone()
            .map(PermissionConfig::try_from_value)
            .transpose()?
            .unwrap_or_default();
        permission_config.mode = cli.resolve_permission_mode(permission_config.mode);
        Ok(PhiRuntimeServices::new()
            .permission_policy(permission_config, Some(working_dir.to_path_buf()))
            .interactive(!cli.print))
    }

    pub(super) async fn assemble_from_resources(
        options: RuntimeBuildOptions<'_>,
        resources: RuntimeResources,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        let resources = resources.capture_extensions()?;
        Box::pin(Self::assemble_candidate(
            options,
            resources,
            None,
            McpContractSource::Capture,
        ))
        .await
    }

    pub(super) async fn assemble(
        &self,
        options: RuntimeBuildOptions<'_>,
        mode: ExtensionLoadMode,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        let resources = self.prepare_resources(&options, mode)?;
        Box::pin(Self::assemble_candidate(
            options,
            resources,
            None,
            McpContractSource::Capture,
        ))
        .await
    }

    fn prepare_resources(
        &self,
        options: &RuntimeBuildOptions<'_>,
        mode: ExtensionLoadMode,
    ) -> anyhow::Result<RuntimeResources> {
        let defaults = match &options.instance.resource_settings {
            Some(settings) => {
                let policy = match &options.instance.resource_policy {
                    Some(policy) => policy.clone(),
                    None => options
                        .instance
                        .settings_manager
                        .as_ref()
                        .ok_or_else(|| {
                            anyhow::anyhow!("resource loading requires a settings manager")
                        })?
                        .resource_policy_for(&options.instance.working_dir)?,
                };
                Self::resource_defaults_with_policy(
                    options.phi.cli,
                    settings,
                    self.defaults.model_catalog.clone(),
                    &options.instance.working_dir,
                    policy,
                )?
            }
            None => self.defaults.clone(),
        };
        let defaults = if matches!(mode, ExtensionLoadMode::PreferStartup)
            && defaults.extension_paths == self.defaults.extension_paths
        {
            RuntimeResources {
                extension_sources: self.defaults.extension_sources.clone(),
                extension_load_failed: self.defaults.extension_load_failed,
                ..defaults
            }
        } else {
            defaults.capture_extensions()?
        };
        let manager = self.defaults.mcp_manager.clone().map(|manager| {
            manager.with_execution_environment(
                defaults.sandbox.clone(),
                crate::security::mcp_transport_policy(options.phi.cli),
            )
        });
        Ok(defaults.mcp_manager(manager))
    }

    pub(super) async fn reassemble(
        runtime: &SessionRuntime,
        session: &Session,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        Self::reassemble_with_mcp(runtime, session, runtime.mcp_snapshot.clone()).await
    }

    pub(super) async fn reassemble_with_mcp(
        runtime: &SessionRuntime,
        session: &Session,
        mcp_snapshot: Option<McpContractSnapshot>,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        let instance = Self::replacement_options(runtime, session, runtime.retained_model(session));
        Self::assemble_from_snapshot(
            runtime,
            session,
            instance,
            runtime.resources.clone(),
            runtime.runtime_config(),
            McpContractSource::Snapshot(mcp_snapshot),
        )
        .await
    }

    pub(super) async fn reassemble_for_selection(
        runtime: &SessionRuntime,
        session: &Session,
        runtime_config: RuntimeConfig,
        catalog: Arc<phi_sdk::models::ModelCatalog>,
        source_settings: Arc<Settings>,
        descriptor: Option<phi_sdk::models::ModelDescriptor>,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        let mut instance = Self::replacement_options(runtime, session, descriptor);
        instance.resource_settings = Some(source_settings);
        let resources = RuntimeResources {
            model_catalog: catalog,
            ..runtime.resources.clone()
        };
        Self::assemble_from_snapshot(
            runtime,
            session,
            instance,
            resources,
            runtime_config,
            McpContractSource::Snapshot(runtime.mcp_snapshot.clone()),
        )
        .await
    }

    fn replacement_options(
        runtime: &SessionRuntime,
        session: &Session,
        descriptor: Option<phi_sdk::models::ModelDescriptor>,
    ) -> AgentInstanceBuildOptions {
        let mut instance = AgentInstanceBuildOptions::from_session(session);
        instance.model_descriptor = descriptor;
        instance.model_requirement = ModelRequirement::inherit(runtime);
        instance.team_capability = runtime.team_capability;
        instance.resource_settings = runtime.source_settings.clone();
        instance
    }

    pub(super) async fn assemble_child_agent(
        runtime: &SessionRuntime,
        session: &Session,
        policy: ChildRuntimePolicy,
        task_list: Option<phi_sdk::tasks::TaskListBinding>,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        let settings = runtime
            .source_settings
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Agent runtime has no source configuration"))?;
        let working_dir = std::path::Path::new(session.working_dir.as_str());
        let sandbox =
            crate::security::execution_sandbox(&runtime.build_inputs.cli, settings, working_dir)?;
        let services = Self::permission_services(&runtime.build_inputs.cli, settings, working_dir)?
            .interactive(!runtime.build_inputs.cli.print)
            .model_catalog(runtime.resources.model_catalog.clone());
        let resources = RuntimeResources {
            sdk: services.sandbox(sandbox.clone()),
            sandbox,
            ..runtime.resources.clone()
        }
        .mcp_manager(runtime.resources.mcp_manager.clone());
        let mut instance = AgentInstanceBuildOptions::for_child(session, task_list);
        instance.model_descriptor = runtime.retained_model(session);
        instance.resource_settings = runtime.source_settings.clone();
        instance.subagent_preparation = Some(Arc::new(policy));
        Self::assemble_from_snapshot(
            runtime,
            session,
            instance,
            resources,
            runtime.runtime_config(),
            McpContractSource::Capture,
        )
        .await
    }

    async fn assemble_from_snapshot(
        runtime: &SessionRuntime,
        session: &Session,
        mut instance: AgentInstanceBuildOptions,
        resources: RuntimeResources,
        runtime_config: RuntimeConfig,
        mcp_source: McpContractSource,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        instance.settings_manager = runtime.settings_manager.clone();
        instance.resource_policy = Some(resources.resource_policy.clone());
        let intent = &runtime.build_inputs;
        if instance.subagent_preparation.is_none() {
            instance.subagent_preparation = intent.subagent_preparation.clone();
        }
        Box::pin(Self::assemble_candidate(
            RuntimeBuildOptions {
                phi: PhiBuildOptions {
                    cli: &intent.cli,
                    provider: &session.provider,
                    model: &session.model,
                    runtime_cfg: runtime_config,
                    context: intent.context.clone(),
                    agent_options: AgentBuildOptions {
                        workflow: intent.workflow,
                        ..Default::default()
                    },
                    hooks: intent.hooks.clone(),
                },
                instance,
            },
            resources,
            Some(runtime.prompts.clone()),
            mcp_source,
        ))
        .await
    }

    async fn assemble_candidate(
        mut options: RuntimeBuildOptions<'_>,
        resources: RuntimeResources,
        prompt_snapshot: Option<Arc<crate::resources::prompts::PromptResources>>,
        mcp_source: McpContractSource,
    ) -> anyhow::Result<PreparedAgentRuntime> {
        let mut resources = resources.isolated_session(&options.instance.permission_allowlist);
        resources.model_catalog = Arc::new(resources.model_catalog.fork());
        resources.sdk = resources.sdk.model_catalog(resources.model_catalog.clone());
        let mut runtime_config = options.phi.runtime_cfg;
        let no_tools =
            options.phi.agent_options.no_tools || runtime_config.no_tools.unwrap_or(false);
        runtime_config.no_tools = Some(no_tools);
        runtime_config.max_tokens = options
            .phi
            .agent_options
            .max_tokens
            .or(runtime_config.max_tokens);
        runtime_config.temperature = options
            .phi
            .agent_options
            .temperature
            .or(runtime_config.temperature);
        if let Some(codemode) = &options.phi.agent_options.codemode {
            runtime_config.extensions.codemode = codemode.clone();
        }
        runtime_config.extensions = runtime_config.extensions.resolve();
        options.phi.runtime_cfg = runtime_config;
        if !options
            .phi
            .runtime_cfg
            .extensions
            .is_enabled(phi_sdk::extension::BuiltinExtension::Mcp)
        {
            resources.mcp_manager = None;
        }
        let build_inputs = Arc::new(RuntimeBuildInputs {
            cli: Arc::new(options.phi.cli.clone()),
            runtime_cfg: options.phi.runtime_cfg.clone(),
            context: options.phi.context.clone(),
            workflow: options.phi.agent_options.workflow,
            hooks: options.phi.hooks.clone(),
            subagent_preparation: options.instance.subagent_preparation.clone(),
        });
        let mcp_snapshot = match (&resources.mcp_manager, mcp_source) {
            (Some(manager), McpContractSource::Capture) if !no_tools => {
                Some(manager.snapshot_tool_contracts().await)
            }
            (Some(_), McpContractSource::Snapshot(snapshot)) if !no_tools => snapshot,
            _ => None,
        };
        if let Some((manager, _)) = &mcp_snapshot {
            resources.sdk = resources.sdk.mcp_manager(manager.clone());
        }
        let memory = options
            .phi
            .runtime_cfg
            .extensions
            .memory
            .clone()
            .unwrap_or_default();
        let validate_tool_rule = |rule: &phi_sdk::tools::ToolRule| {
            if let Some((_, contracts)) = &mcp_snapshot {
                return contracts.validate_tool_rule(rule);
            }
            Ok(())
        };
        options
            .phi
            .context
            .validate_agent_tool_declarations(&validate_tool_rule)?;
        if options.instance.check_startup_agent
            && let Some(agent) = &options.instance.startup_agent
        {
            require_agent(&options.phi.context, agent.name())?;
        }
        let prompts = Arc::new(match prompt_snapshot {
            Some(prompts) => prompts.revalidated(&validate_tool_rule),
            None => crate::resources::prompts::PromptResources::load_with_validation(
                &resources.resource_policy,
                &phi_sdk::extension::builtin_skills(&options.phi.runtime_cfg),
                &validate_tool_rule,
            ),
        });
        let mut prompt_hooks = Vec::new();
        if !options.instance.delegated_child {
            prompt_hooks.extend(prompts.system_prompt_hook());
        }
        prompt_hooks.extend(options.phi.hooks);
        let background_startup = !options.phi.cli.print && options.phi.cli.command.is_none();
        let file_policy = crate::security::FileProtection::current();
        let hooks = phi_sdk::extension::memory::MemoryHooks::new(
            phi_sdk::extension::memory::settings_from_config(&memory),
        )
        .context_path_policy(move |path| file_policy.resolve(path).is_ok());
        let hooks = if background_startup {
            hooks.background_startup()
        } else {
            hooks
        };
        let hooks = if options.instance.delegated_child {
            hooks.prompt_only()
        } else {
            hooks
        };
        let agent_diagnostics = options
            .phi
            .context
            .agent_diagnostics()
            .iter()
            .map(|diagnostic| {
                crate::resources::format_diagnostic(
                    "Agent conflicts",
                    &diagnostic.path,
                    &diagnostic.message,
                )
            })
            .collect();
        let compact_enabled = options.phi.runtime_cfg.resolve_compact_enabled();
        let background_required = options.phi.runtime_cfg.agent_background;
        let thinking_level = options.phi.runtime_cfg.default_thinking_level.clone();
        let model = options.instance.model_descriptor.take().or_else(|| {
            resources
                .model_catalog
                .get(options.phi.provider, options.phi.model)
        });
        anyhow::ensure!(
            model.is_some()
                || options
                    .instance
                    .model_requirement
                    .allows_unselected(options.phi.model),
            "unknown model {}/{}",
            options.phi.provider,
            options.phi.model
        );
        let supported_thinking_levels = model
            .as_ref()
            .map(|model| model.supported_thinking_levels())
            .unwrap_or_default();
        let resolved_thinking_level = thinking_level
            .as_deref()
            .and_then(phi_sdk::models::ThinkingLevel::parse)
            .and_then(|level| model.as_ref()?.resolved_thinking_level(level));
        let source_settings = options.instance.resource_settings.clone();
        let settings_manager = options.instance.settings_manager.clone();
        let hook_trust = settings_manager
            .as_ref()
            .map(|manager| manager.hook_workspace_trust(&options.instance.working_dir))
            .transpose()?
            .flatten();
        let hook_policy = match hook_trust {
            Some(crate::config::HookTrust::Disabled) => {
                phi_sdk::extension::ExtensionHookPolicy::Disabled
            }
            _ => phi_sdk::extension::ExtensionHookPolicy::Enabled,
        };
        // Follow Claude Code's interactive-only teammate policy; named children stay subagents.
        // https://code.claude.com/docs/en/agent-teams#enable-agent-teams
        let team_capability =
            if options.phi.cli.print || options.phi.cli.rpc || options.phi.cli.command.is_some() {
                phi_sdk::agent_manager::TeamCapability::Disabled
            } else {
                options
                    .instance
                    .resource_settings
                    .as_ref()
                    .and_then(|settings| settings.agent.team)
                    .map(|enabled| {
                        if enabled {
                            phi_sdk::agent_manager::TeamCapability::Enabled
                        } else {
                            phi_sdk::agent_manager::TeamCapability::Disabled
                        }
                    })
                    .unwrap_or(options.instance.team_capability)
            };
        let generation_id = uuid::Uuid::new_v4().to_string();
        let workflow_tool = super::session::WorkflowTool::default();
        let workflow_enabled =
            options.phi.agent_options.workflow && !no_tools && options.phi.cli.command.is_none();
        let workflow_requested = workflow_enabled && options.phi.cli.workflow;
        let tools = workflow_enabled.then(|| workflow_tool.declaration(generation_id.clone()));
        let mut builder = Phi::builder()
            .runtime_config(options.phi.runtime_cfg)
            .context(options.phi.context)
            .hooks(prompt_hooks)
            .prompt_expander(prompts.clone())
            .command_hooks(
                source_settings
                    .as_ref()
                    .and_then(|settings| settings.hooks.as_ref())
                    .filter(|_| hook_trust != Some(crate::config::HookTrust::Disabled))
                    .map(|hooks| hooks.commands.clone())
                    .unwrap_or_default(),
            )
            .tools(tools)
            .extension_sources(
                resources.extension_sources.clone(),
                Self::extension_runtime_services(&resources.sdk, resources.sandbox.clone())
                    .hook_policy(hook_policy),
            )
            .memory_extension(hooks);
        if let Some(api_key) = &options.phi.cli.api_key {
            builder = builder.api_key(api_key.clone());
        }
        let phi = match model {
            Some(model) => builder.model(model).build(),
            None => builder.build_model_unselected(),
        }?
        .with_runtime_services(resources.sdk.clone());
        let working_dir = options.instance.working_dir.clone();
        let instance = Self::prepare_instance(&phi, options.instance, team_capability).await?;
        let auto_compact_window = instance.auto_compact_window();
        let sdk_resources = instance.resources();
        resources.extensions = sdk_resources
            .extensions()
            .ok_or_else(|| anyhow::anyhow!("prepared extension runtime is missing"))?;
        Self::validate_hook_trust(
            &working_dir,
            hook_trust,
            &options.phi.cli,
            source_settings.as_deref(),
            &resources.extensions,
        )?;
        let runtime = SessionRuntime {
            generation_id,
            workflow_tool,
            workflow_requested,
            workflow_enabled,
            phi,
            sdk_resources,
            resources,
            memory,
            prompts,
            thinking_level,
            supported_thinking_levels,
            resolved_thinking_level,
            agent_diagnostics,
            compact_enabled,
            auto_compact_window,
            background_required,
            team_capability,
            build_inputs,
            source_settings,
            settings_manager,
            mcp_snapshot,
        };
        Ok(PreparedAgentRuntime { instance, runtime })
    }

    async fn prepare_instance(
        phi: &Phi,
        options: AgentInstanceBuildOptions,
        team_capability: phi_sdk::agent_manager::TeamCapability,
    ) -> anyhow::Result<AgentInstanceCandidate> {
        let task_list = options.resolve_task_list(team_capability)?;
        let mut builder = phi
            .agent_instance_builder()
            .team_capability(team_capability)
            .working_dir(options.working_dir)
            .transcript(options.transcript);
        if let Some(definition) = options.startup_agent {
            builder = builder.definition(definition);
        }
        if let Some(binding) = task_list {
            builder = builder.task_list(binding);
        }
        if options.delegated_child {
            builder = builder.delegated_child();
        }
        if let Some(preparation) = options.subagent_preparation {
            builder = builder.subagent_preparation(preparation);
        }
        Ok(builder.build().await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phi_sdk::agent_manager::TeamCapability::{Disabled, Enabled};

    #[test]
    fn task_list_selection_preserves_saved_explicit_and_inherited_scope() {
        let session =
            crate::session::new("unused", "unused", 1_000, &std::env::current_dir().unwrap());
        for capability in [Disabled, Enabled] {
            let mut options = AgentInstanceBuildOptions::from_session(&session);
            let expected = if capability == Enabled {
                phi_sdk::agent_manager::team_namespace(session.id.as_str()).unwrap()
            } else {
                session.id.to_string()
            };
            assert_eq!(
                options
                    .resolve_task_list(capability)
                    .unwrap()
                    .unwrap()
                    .list_id(),
                expected
            );
            options.task_list_id = Some("saved".into());
            assert_eq!(
                options
                    .resolve_task_list(capability)
                    .unwrap()
                    .unwrap()
                    .list_id(),
                "saved"
            );
            let binding =
                phi_sdk::tasks::TaskListBinding::new("/tmp/phi-explicit-tasks", "explicit")
                    .unwrap();
            options.task_list = Some(Some(binding.clone()));
            assert!(options.resolve_task_list(capability).is_err());
            options.task_list_id = None;
            assert_eq!(
                options.resolve_task_list(capability).unwrap(),
                Some(binding.clone())
            );
            options.task_list = Some(None);
            assert!(options.resolve_task_list(capability).unwrap().is_none());
            let child = AgentInstanceBuildOptions::for_child(&session, Some(binding.clone()));
            assert_eq!(child.resolve_task_list(capability).unwrap(), Some(binding));
            let child = AgentInstanceBuildOptions::for_child(&session, None);
            assert!(child.resolve_task_list(capability).unwrap().is_none());
        }
    }
}

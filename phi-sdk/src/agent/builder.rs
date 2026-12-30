use crate::agent::options::AgentOptions;
use crate::agent::tools;
use crate::config::{ImageResizeLimits, RuntimeConfig};
use crate::context::ContextFiles;
use crate::extension::mcp::McpClientManager;
use crate::harness::agentic_loop::AgentRuntime;
use crate::permission::runtime::PermissionRuntime;
use crate::provider::ProviderApi;
use crate::provider::generation::GenerationModel;
use crate::sandbox::Sandbox;
use crate::tools::{
    ToolAuthorization, ToolCatalogBuilder, ToolMetadata, ToolOwner, ToolPromptMetadata,
    ToolRegistration, ToolRegistry, canonical_tool_name,
};
use rig::tool::Tool;
use std::collections::HashMap;
use std::sync::Arc;

pub(crate) struct RuntimeBuildContext<'a> {
    pub(crate) definition: Option<&'a crate::agents::AgentDefinition>,
    pub(crate) tool_policy: crate::tools::ToolPolicy,
    pub(crate) options: &'a AgentOptions,
    pub(crate) cfg: &'a RuntimeConfig,
    pub(crate) context: &'a ContextFiles,
    pub(crate) working_dir: &'a std::path::Path,
    pub(crate) permission: Option<PermissionRuntime>,
    pub(crate) sandbox: Sandbox,
    pub(crate) extensions: Option<&'a Arc<crate::extension::ExtensionRuntime>>,
    pub(crate) tool_declarations: &'a [crate::tools::ToolDeclaration],
    pub(crate) mcp_manager: Option<&'a McpClientManager>,
}

struct ToolBuildContext<'a> {
    working_dir: &'a std::path::Path,
    options: &'a AgentOptions,
    agents: &'a crate::agent::custom::AgentCatalog,
    image_resize: Option<ImageResizeLimits>,
    permission: Option<PermissionRuntime>,
    sandbox: Sandbox,
    cfg: &'a RuntimeConfig,
    extensions: Option<&'a Arc<crate::extension::ExtensionRuntime>>,
    tool_declarations: &'a [crate::tools::ToolDeclaration],
    mcp_manager: Option<&'a McpClientManager>,
}

pub(crate) async fn build_runtime_inner<M: GenerationModel + Clone + 'static>(
    model: M,
    provider_api: ProviderApi,
    descriptor: crate::models::ModelDescriptor,
    build: RuntimeBuildContext<'_>,
) -> anyhow::Result<AgentRuntime<M>> {
    let RuntimeBuildContext {
        definition,
        tool_policy,
        options,
        cfg,
        context,
        working_dir,
        permission,
        sandbox,
        extensions,
        tool_declarations,
        mcp_manager,
    } = build;
    let max_tokens = resolve_max_tokens(options.max_tokens, descriptor.max_output_tokens);
    let temperature = options.temperature;
    anyhow::ensure!(
        provider_api == descriptor.api,
        "model protocol does not match runtime"
    );
    let reasoning = model_reasoning(&descriptor, options, cfg)?;
    let tools = build_tool_registry(ToolBuildContext {
        working_dir,
        options,
        agents: &context.agent_catalog,
        image_resize: cfg
            .images
            .auto_resize
            .then(|| descriptor.input_limits.unwrap_or_default().images.resize),
        permission,
        sandbox,
        cfg,
        extensions,
        tool_declarations,
        mcp_manager,
    })
    .await?
    .with_policy(tool_policy.allowed, tool_policy.disallowed);
    let preamble = crate::context::build_system_prompt(
        context,
        definition.map(crate::agents::AgentDefinition::prompt),
        cfg.agent_mode,
        cfg.mode_prompt_override.as_deref(),
        &tools.prompt_summary(),
        &tools.prompt_guidelines(),
        working_dir,
    );

    Ok(AgentRuntime::new(model, Some(preamble), tools)
        .with_turn_limit(definition.and_then(crate::agents::AgentDefinition::max_turns_limit))
        .usage_model(&descriptor.provider, &descriptor.id)
        .history_policy(
            descriptor.api,
            crate::provider::ProviderHistoryPolicy::for_model(descriptor.api, &descriptor.input),
        )
        .model_cost(descriptor.cost)
        .max_provider_retry_delay(cfg.max_provider_retry_delay_ms)
        .telemetry_guard(cfg.telemetry_guard.clone())
        .max_tokens(max_tokens)
        .temperature(temperature)
        .static_context(Vec::new())
        .thinking_level(
            options
                .thinking_level
                .as_deref()
                .or_else(|| cfg.default_thinking_level()),
        )
        .reasoning(reasoning)
        .tool_choice(None))
}

fn resolve_max_tokens(explicit: Option<u64>, descriptor: u64) -> Option<u64> {
    explicit.or(Some(descriptor))
}

pub(crate) fn model_reasoning(
    descriptor: &crate::models::ModelDescriptor,
    options: &AgentOptions,
    cfg: &RuntimeConfig,
) -> Result<crate::provider::generation::ReasoningSettings, rig::error::ProviderError> {
    crate::provider::generation::ReasoningSettings::new(
        descriptor,
        options
            .thinking_level
            .as_deref()
            .or_else(|| cfg.default_thinking_level()),
        cfg.openai_reasoning.as_ref(),
    )
}

async fn build_tool_registry(build: ToolBuildContext<'_>) -> anyhow::Result<ToolRegistry> {
    let no_tools = build.options.no_tools;
    let config = build.cfg;
    let mode = config.agent_mode;
    let codemode = build.cfg.extensions.codemode.clone();
    let permission = build.permission.clone();
    let mcp_manager = build.mcp_manager.cloned();
    let tools = build_tools(build).await;

    let mut catalog = ToolCatalogBuilder::new(no_tools);
    catalog.permission(permission);
    for registration in tools {
        catalog.register(registration);
    }
    Ok(catalog
        .build()?
        .with_runtime_policy(config)
        .with_mode(mode)
        .with_codemode_config(codemode)
        .with_mcp_manager(mcp_manager))
}

fn builtin_tool_metadata() -> HashMap<String, ToolMetadata> {
    HashMap::from([
        (
            "Read".to_string(),
            ToolMetadata::prompt(
                ToolPromptMetadata::new("Read file contents")
                    .with_guidelines(["Use Read to examine files before editing."]),
            ),
        ),
        (
            "Write".to_string(),
            ToolMetadata::prompt(
                ToolPromptMetadata::new("Create or overwrite files")
                    .with_guidelines(["Use Write only for new files or complete rewrites."]),
            ),
        ),
        (
            "Edit".to_string(),
            ToolMetadata::prompt(
                ToolPromptMetadata::new("Make precise file edits by exact text replacement")
                    .with_guidelines(["Use Edit for targeted changes. Batch disjoint changes to the same file in one call; merge overlapping changes."]),
            ),
        ),
        (
            "Bash".to_string(),
            ToolMetadata::prompt(
                ToolPromptMetadata::new("Execute bash commands")
                    .with_guidelines(["Use Bash for running commands, tests, and git operations."]),
            ),
        ),
        (
            "Grep".to_string(),
            ToolMetadata::prompt(
                ToolPromptMetadata::new("Search file contents with regex")
                    .with_guidelines(["Use Grep to search file contents."]),
            ),
        ),
        (
            "Glob".to_string(),
            ToolMetadata::prompt(
                ToolPromptMetadata::new("Find files by glob pattern")
                    .with_guidelines(["Use Glob to find files by name or path pattern."]),
            ),
        ),
        (
            "Agent".to_string(),
            ToolMetadata::sequential(ToolPromptMetadata::new(
                "Create independent Agents, discover members and exchange messages",
            )),
        ),
        (
            tools::task::TaskTool::NAME.to_string(),
            ToolMetadata::sequential(ToolPromptMetadata::new("Create, get, list or update recorded work using action")
                .with_guidelines([
                    "Use Task action=update to set in_progress when starting and completed before reporting completion. Replies and active_form never change status.",
                ])),
        ),
    ])
}

async fn build_tools(build: ToolBuildContext<'_>) -> Vec<ToolRegistration> {
    let ToolBuildContext {
        working_dir,
        options,
        agents,
        image_resize,
        permission,
        sandbox,
        cfg,
        extensions,
        tool_declarations,
        mcp_manager,
    } = build;
    let metadata = builtin_tool_metadata();
    let mut registrations = if options.no_tools {
        Vec::new()
    } else {
        base_tool_registrations(
            options,
            agents,
            permission.clone(),
            sandbox,
            working_dir,
            &metadata,
            image_resize,
        )
    };
    if !options.no_tools {
        registrations.push(crate::harness::agentic_loop::search_registration());
    }
    registrations.extend(
        tool_declarations
            .iter()
            .map(crate::tools::ToolDeclaration::registration),
    );

    registrations.extend(
        crate::extension::collect_tool_registrations(
            extensions,
            crate::extension::ExtensionToolContext {
                config: cfg,
                options,
                permission,
                mcp: mcp_manager,
            },
        )
        .await,
    );
    registrations
}

fn builtin_registration<T>(
    tool: T,
    metadata: &HashMap<String, ToolMetadata>,
    authorization: ToolAuthorization,
) -> ToolRegistration
where
    T: Tool + 'static,
{
    let tool_metadata = metadata
        .get(&canonical_tool_name(T::NAME))
        .cloned()
        .unwrap_or_default()
        .with_authorization(authorization)
        .with_builtin_defaults();
    ToolRegistration::phi(tool, "builtin", ToolOwner::Phi, tool_metadata)
}

fn base_tool_registrations(
    options: &AgentOptions,
    agents: &crate::agent::custom::AgentCatalog,
    permission: Option<PermissionRuntime>,
    sandbox: Sandbox,
    working_dir: &std::path::Path,
    metadata: &HashMap<String, ToolMetadata>,
    image_resize: Option<ImageResizeLimits>,
) -> Vec<ToolRegistration> {
    let mut registrations = Vec::new();
    if let Some(sender) = &options.agent_sender {
        registrations.push(builtin_registration(
            tools::AgentTool::new(sender.clone(), agents, permission.clone()),
            metadata,
            ToolAuthorization::AgentOperation,
        ));
    }
    if let Some(sender) = &options.task_sender {
        use tools::task::{TaskDispatcher, TaskTool};
        registrations.push(builtin_registration(
            TaskTool(TaskDispatcher::new(sender.clone())),
            metadata,
            ToolAuthorization::TaskOperation,
        ));
    }
    registrations.push(
        builtin_registration(
            tools::ReadTool::new(permission.clone(), working_dir.to_path_buf(), image_resize),
            metadata,
            ToolAuthorization::ResolvedPath,
        )
        .with_script_output_schema(tools::ReadTool::script_output_schema()),
    );
    let file_access = Arc::new(sandbox.clone());
    registrations.push(builtin_registration(
        tools::WriteTool::new(
            permission.clone(),
            working_dir.to_path_buf(),
            file_access.clone(),
        ),
        metadata,
        ToolAuthorization::ResolvedPath,
    ));
    registrations.push(builtin_registration(
        tools::EditTool::new(permission.clone(), working_dir.to_path_buf(), file_access),
        metadata,
        ToolAuthorization::ResolvedPath,
    ));
    registrations.push(builtin_registration(
        tools::BashTool::new(permission.clone(), sandbox)
            .with_dispatcher(options.bash_sender.clone()),
        metadata,
        ToolAuthorization::CommandEvidence,
    ));
    registrations.push(builtin_registration(
        tools::GrepTool::new(permission.clone(), working_dir.to_path_buf()),
        metadata,
        ToolAuthorization::ResolvedPath,
    ));
    registrations.push(builtin_registration(
        tools::GlobTool::new(permission, working_dir.to_path_buf()),
        metadata,
        ToolAuthorization::ResolvedPath,
    ));
    registrations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn agent_tool_requires_selection() {
        let working_dir = std::env::current_dir().unwrap();
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let options = AgentOptions {
            agent_sender: Some(sender),
            ..Default::default()
        };
        let permission = PermissionRuntime::open();
        for (entries, available) in [
            (&[][..], false),
            (&["+Agent"][..], true),
            (&["+Agent", "-Agent"][..], false),
        ] {
            let config = RuntimeConfig {
                default_tools: (!entries.is_empty()).then(|| {
                    let entries = entries
                        .iter()
                        .map(|name| (*name).into())
                        .collect::<Vec<_>>();
                    RuntimeConfig::resolve_default_tools(None, &entries)
                }),
                ..Default::default()
            };
            let registry = build_tool_registry(ToolBuildContext {
                working_dir: &working_dir,
                options: &options,
                agents: &crate::agents::AgentCatalog::default(),
                image_resize: None,
                permission: Some(permission.clone()),
                sandbox: Sandbox::new(false, working_dir.clone()).unwrap(),
                cfg: &config,
                extensions: None,
                tool_declarations: &[],
                mcp_manager: None,
            })
            .await
            .unwrap();
            assert_eq!(registry.is_available("Agent"), available, "{entries:?}");
            for &name in RuntimeConfig::DEFAULT_TOOLS {
                assert!(registry.is_available(name), "{name}");
            }
        }
    }

    #[test]
    fn preserves_agent_thinking_precedence() {
        let descriptor = crate::models::ModelDescriptor {
            provider: "openai".into(),
            id: "reasoning-model".into(),
            name: "Reasoning model".into(),
            api: ProviderApi::OpenAiResponses,
            reasoning: true,
            thinking_level_map: Default::default(),
            input: vec![crate::models::ModelInput::Text],
            input_limits: None,
            context_window: 128_000,
            max_output_tokens: 16_384,
            cost: Default::default(),
        };
        let config = RuntimeConfig {
            default_thinking_level: Some("high".into()),
            ..Default::default()
        };
        let mut options = AgentOptions::default();
        let request = |options: &AgentOptions| {
            model_reasoning(&descriptor, options, &config)
                .unwrap()
                .apply(rig::completion::CompletionRequest::new("Inspect."))
        };
        assert_eq!(
            request(&options).options.reasoning,
            Some(rig::completion::Effort::High.into())
        );
        for level in descriptor.supported_thinking_levels() {
            options.thinking_level = Some(level.as_str().into());
            let expected = if level == crate::models::ThinkingLevel::Off {
                rig::completion::Reasoning::Off
            } else {
                serde_json::from_value::<rig::completion::Effort>(serde_json::json!(level.as_str()))
                    .unwrap()
                    .into()
            };
            let request = request(&options);
            assert_eq!(request.options.reasoning, Some(expected));
            assert!(request.additional_params.is_none());
        }
    }
}

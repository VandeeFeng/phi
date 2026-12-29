use super::{AgentRunner, AgenticLoop};
use crate::config::TelemetryGuard;
use crate::harness::manager::preparation::DelegationMode;
use crate::hooks::{HookRegistry, SystemPromptPreparation};
use crate::provider::AnyRuntime;
use crate::provider::generation::{
    GenerationModel, GuardScope, PreparedGeneration, ReasoningSettings, RequestMessage,
    apply_prompt_cache, assemble_request, guard_model_input,
};
use crate::tools::ToolRegistry;
use rig::completion::{CacheRetention, CompletionRequest, Document};
use rig::message::ToolChoice;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const DEFAULT_PROVIDER_RETRY_LIMIT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct AgentRuntime<M>
where
    M: GenerationModel,
{
    model: M,
    provider_id: String,
    model_id: String,
    api: Option<crate::provider::ProviderApi>,
    model_cost: crate::models::ModelCost,
    history_policy: crate::provider::ProviderHistoryPolicy,
    system_prompt: Option<String>,
    prompt_preparation: Option<Arc<SystemPromptPreparation>>,
    turn_instruction: Option<String>,
    tools: ToolRegistry,
    request_tools: Option<ToolRegistry>,
    static_context: Vec<Document>,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    turn_limit: Option<usize>,
    provider_retry_limit: Duration,
    telemetry_guard: TelemetryGuard,
    reasoning: ReasoningSettings,
    prompt_cache: Option<CacheRetention>,
    thinking_level: Option<String>,
    tool_choice: Option<ToolChoice>,
    directed_delegation: Option<Arc<OnceLock<DelegationMode>>>,
}

impl<M> AgentRuntime<M>
where
    M: GenerationModel + Clone,
{
    pub fn new(model: M, system_prompt: Option<String>, tools: ToolRegistry) -> Self {
        Self {
            model,
            provider_id: String::new(),
            model_id: String::new(),
            api: None,
            model_cost: crate::models::ModelCost::default(),
            history_policy: crate::provider::ProviderHistoryPolicy::default(),
            system_prompt,
            prompt_preparation: None,
            turn_instruction: None,
            tools,
            request_tools: None,
            static_context: Vec::new(),
            temperature: None,
            max_tokens: None,
            turn_limit: None,
            provider_retry_limit: DEFAULT_PROVIDER_RETRY_LIMIT,
            telemetry_guard: TelemetryGuard::default(),
            reasoning: ReasoningSettings::default(),
            prompt_cache: None,
            thinking_level: None,
            tool_choice: None,
            directed_delegation: None,
        }
    }

    fn defer_system_prompt(mut self, hooks: &HookRegistry, working_dir: &std::path::Path) -> Self {
        let preparation = Arc::new(SystemPromptPreparation::new(
            crate::core::lifecycle::BuildSystemPromptEvent {
                system_prompt: self.system_prompt.clone().unwrap_or_default(),
                cwd: Some(working_dir.display().to_string()),
            },
        ));
        hooks.defer_system_prompt(&preparation);
        self.prompt_preparation = Some(preparation);
        self
    }

    pub(super) async fn prepare_system_prompt(&mut self, hooks: &HookRegistry) {
        if let Some(preparation) = self.prompt_preparation.take() {
            self.system_prompt = Some(preparation.finish(hooks).await);
        }
    }

    pub(crate) fn validate_turn_policy(
        &self,
        policy: &crate::core::turn::TurnToolPolicy,
    ) -> Result<(), crate::tools::ToolRuleError> {
        self.tools.validate_turn_policy(policy)
    }

    pub(crate) fn is_tool_available(&self, name: &str) -> bool {
        self.tools.is_available(name)
    }

    pub fn usage_model(mut self, provider: impl Into<String>, model: impl Into<String>) -> Self {
        self.provider_id = provider.into();
        self.model_id = model.into();
        self
    }

    pub fn model_cost(mut self, cost: crate::models::ModelCost) -> Self {
        self.model_cost = cost;
        self
    }

    pub(crate) fn history_policy(
        mut self,
        api: crate::provider::ProviderApi,
        policy: crate::provider::ProviderHistoryPolicy,
    ) -> Self {
        self.api = Some(api);
        self.history_policy = policy;
        self
    }

    pub fn temperature(mut self, temperature: Option<f64>) -> Self {
        self.temperature = temperature;
        self
    }

    pub(crate) fn max_provider_retry_delay(mut self, milliseconds: Option<u64>) -> Self {
        if let Some(milliseconds) = milliseconds {
            self.provider_retry_limit = Duration::from_millis(milliseconds);
        }
        self
    }

    pub(crate) fn telemetry_guard(mut self, guard: TelemetryGuard) -> Self {
        self.telemetry_guard = guard;
        self
    }

    pub(crate) fn with_turn_limit(mut self, limit: Option<usize>) -> Self {
        self.turn_limit = limit;
        self
    }

    pub(super) fn turn_limit(&self) -> Option<usize> {
        self.turn_limit
    }

    pub fn max_tokens(mut self, max_tokens: Option<u64>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn static_context(mut self, context: Vec<Document>) -> Self {
        self.static_context = context;
        self
    }

    pub(crate) fn thinking_level(mut self, level: Option<&str>) -> Self {
        self.thinking_level = level.map(str::to_owned);
        self
    }

    pub(super) fn execution_facts(
        &self,
        response: &rig::completion::CompletionResponse,
    ) -> crate::transcript::AssistantExecution {
        let mut execution = crate::provider::generation::response_execution(response, self.api);
        execution.thinking_level = self.thinking_level.as_deref().map(Into::into);
        execution
    }

    pub(crate) fn reasoning(mut self, settings: ReasoningSettings) -> Self {
        self.reasoning = settings;
        self
    }

    pub(crate) fn prompt_cache(mut self, cache: Option<CacheRetention>) -> Self {
        self.prompt_cache = cache;
        self
    }

    pub fn tool_choice(mut self, choice: Option<ToolChoice>) -> Self {
        self.tool_choice = choice;
        self
    }

    pub fn system_prompt(mut self, prompt: Option<String>) -> Self {
        self.system_prompt = prompt;
        self
    }

    pub fn append_system_prompt(mut self, prompt: impl AsRef<str>) -> Self {
        match &mut self.system_prompt {
            Some(system_prompt) => {
                system_prompt.push_str("\n\n");
                system_prompt.push_str(prompt.as_ref());
            }
            None => self.system_prompt = Some(prompt.as_ref().to_string()),
        }
        self
    }

    pub(crate) fn directed_delegation(mut self, admitted: Arc<OnceLock<DelegationMode>>) -> Self {
        self.directed_delegation = Some(admitted);
        self
    }

    fn turn_instruction(mut self, instruction: String) -> Self {
        self.turn_instruction = Some(instruction);
        self
    }

    pub fn model(mut self, model: M) -> Self {
        self.model = model;
        self
    }

    pub fn tool_policy(mut self, selected: Option<Vec<String>>, excluded: Vec<String>) -> Self {
        self.tools = self.tools.with_policy(selected, excluded);
        self
    }

    fn request_system_prompt(
        &self,
        mut prompt: String,
        tools: Option<&ToolRegistry>,
        codemode: Option<String>,
    ) -> String {
        crate::context::replace_prompt_section(
            &mut prompt,
            "<available_tools>",
            "</available_tools>",
            &tools.map_or_else(|| "(none)".to_string(), ToolRegistry::prompt_summary),
        );
        crate::context::replace_prompt_section(
            &mut prompt,
            "<tool_guidelines>",
            "</tool_guidelines>",
            &tools
                .map(ToolRegistry::prompt_guidelines)
                .unwrap_or_default(),
        );
        if let Some(section) = codemode {
            prompt.push_str("\n\n<codemode>\n");
            prompt.push_str(&section);
            prompt.push_str("\n</codemode>");
        }
        if let Some(instruction) = &self.turn_instruction {
            prompt.push_str("\n\n");
            prompt.push_str(instruction);
        }
        prompt
    }

    async fn context_tokens(
        &self,
        transcript: &crate::transcript::Transcript,
        appendix: Option<&str>,
    ) -> anyhow::Result<(u64, u64, u64, u64)> {
        use crate::transcript::Transcript;
        let base_prompt = match (
            self.prompt_preparation
                .as_ref()
                .and_then(|prompt| prompt.prepared()),
            self.system_prompt.as_deref(),
            appendix,
        ) {
            (Some(prepared), _, _) => Some(prepared.to_owned()),
            (None, Some(base), Some(section)) => Some(format!("{base}\n\n{section}")),
            (None, base, section) => base.or(section).map(str::to_owned),
        };
        let tools = self
            .tools()
            .cached_request_tools(super::search::read_loaded_tools(transcript))
            .await?;
        let prompt = if let Some(base_prompt) = base_prompt {
            self.request_system_prompt(
                base_prompt,
                Some(&tools),
                tools.projected_codemode_prompt().await,
            )
        } else {
            String::new()
        };
        let appendix = appendix
            .filter(|section| prompt.contains(section))
            .map_or(0, Transcript::estimate_tokens);
        let system_prompt = if prompt.is_empty() {
            0
        } else {
            Transcript::estimate_tokens(&prompt).saturating_sub(appendix)
        };
        let (system_tools, mcp_tools) = tools.declaration_tokens()?;
        Ok((system_prompt, appendix, system_tools, mcp_tools))
    }

    pub(super) async fn request(
        &self,
        messages: Vec<RequestMessage>,
    ) -> Result<(CompletionRequest, Vec<GuardScope>), rig::error::ProviderError> {
        let (messages, mut guard_scopes): (Vec<_>, Vec<_>) = self
            .history_policy
            .prepare_scoped(messages)
            .into_iter()
            .map(|entry| (entry.message, entry.guard_scope))
            .unzip();
        let tools =
            (self.directed_mode() != Some(DelegationMode::Foreground)).then(|| self.tools());
        let declarations = tools
            .map(ToolRegistry::provider_declarations)
            .unwrap_or_default();
        let mut request = assemble_request(messages)?
            .temperature(self.temperature)
            .max_tokens(self.max_tokens)
            .documents(self.static_context.clone())
            .tools(declarations);

        if let Some(prompt) = self.system_prompt.clone() {
            let codemode = match tools {
                Some(tools) => tools.codemode_prompt().await,
                None => None,
            };
            request = request.preamble(self.request_system_prompt(prompt, tools, codemode));
            guard_scopes.insert(0, GuardScope::Standard);
        }
        if tools.is_none() {
            request = request.tool_choice(ToolChoice::None);
        } else if let Some(tool_choice) = &self.tool_choice {
            request = request.tool_choice(tool_choice.clone());
        }

        Ok((
            apply_prompt_cache(self.reasoning.apply(request), self.prompt_cache),
            guard_scopes,
        ))
    }

    pub(super) fn prepare_generation(
        &self,
        mut request: CompletionRequest,
        guard_scopes: &[GuardScope],
        hooks: &HookRegistry,
    ) -> Result<PreparedGeneration<M>, rig::error::ProviderError> {
        guard_model_input(
            &self.telemetry_guard,
            &mut request,
            guard_scopes,
            |message| {
                hooks.record_notices([crate::hooks::HookNotice::Warning { message }]);
            },
        )?;
        PreparedGeneration::new(self.model.clone(), request)
    }
}

impl<M: GenerationModel> AgentRuntime<M> {
    pub(super) fn provider_retry_limit(&self) -> Duration {
        self.provider_retry_limit
    }

    pub(super) fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub(super) fn provider_api(&self) -> Option<crate::provider::ProviderApi> {
        self.api
    }

    pub(super) fn model_id(&self) -> &str {
        &self.model_id
    }

    pub(super) fn cost(&self) -> &crate::models::ModelCost {
        &self.model_cost
    }

    pub(super) fn tools(&self) -> &ToolRegistry {
        self.request_tools.as_ref().unwrap_or(&self.tools)
    }

    pub(super) async fn restore_loaded_tools(
        &mut self,
        tools: std::collections::BTreeMap<String, Option<String>>,
    ) -> anyhow::Result<()> {
        if self.directed_mode() == Some(DelegationMode::Foreground) {
            return Ok(());
        }
        self.request_tools = Some(
            self.tools
                .direct_registry()
                .await?
                .loaded_registry(tools)
                .await?,
        );
        Ok(())
    }

    pub(super) fn is_directed(&self) -> bool {
        self.directed_delegation.is_some()
    }

    pub(super) fn directed_mode(&self) -> Option<DelegationMode> {
        self.directed_delegation.as_ref()?.get().copied()
    }
}

macro_rules! map_runtime {
    ($runtime:expr, |$inner:ident| $body:expr) => {
        match $runtime {
            AnyRuntime::Native {
                api,
                runtime: $inner,
            } => AnyRuntime::Native {
                api,
                runtime: $body,
            },
            AnyRuntime::ChatGPT($inner) => AnyRuntime::ChatGPT($body),
        }
    };
}

macro_rules! dispatch_runtime {
    ($runtime:expr, |$inner:ident| $body:expr) => {
        match $runtime {
            AnyRuntime::Native {
                runtime: $inner, ..
            } => $body,
            AnyRuntime::ChatGPT($inner) => $body,
        }
    };
}

pub(in crate::harness) use dispatch_runtime;

impl AnyRuntime {
    pub(crate) fn defer_system_prompt(
        self,
        hooks: &HookRegistry,
        working_dir: &std::path::Path,
    ) -> Self {
        map_runtime!(self, |runtime| runtime
            .defer_system_prompt(hooks, working_dir))
    }

    pub(crate) async fn context_tokens(
        &self,
        transcript: &crate::transcript::Transcript,
        appendix: Option<&str>,
    ) -> anyhow::Result<(u64, u64, u64, u64)> {
        dispatch_runtime!(self, |runtime| runtime
            .context_tokens(transcript, appendix)
            .await)
    }

    pub(crate) fn output_limit(&self) -> u64 {
        dispatch_runtime!(self, |runtime| runtime.max_tokens.unwrap_or(0))
    }

    pub(crate) async fn get_all_tools(&self) -> anyhow::Result<Vec<crate::tools::ToolInfo>> {
        dispatch_runtime!(self, |runtime| runtime.tools().get_all_tools().await)
    }

    pub(crate) fn is_tool_available(&self, name: &str) -> bool {
        dispatch_runtime!(self, |runtime| runtime.is_tool_available(name))
    }

    pub fn append_system_prompt(self, prompt: impl AsRef<str>) -> Self {
        map_runtime!(self, |runtime| runtime.append_system_prompt(prompt))
    }

    pub(crate) fn turn_instruction(self, instruction: String) -> Self {
        map_runtime!(self, |runtime| runtime.turn_instruction(instruction))
    }

    pub(crate) fn directed_delegation(self, admitted: Arc<OnceLock<DelegationMode>>) -> Self {
        map_runtime!(self, |runtime| runtime.directed_delegation(admitted))
    }

    pub(crate) fn delegated_tools(self, definition: &crate::agents::AgentDefinition) -> Self {
        let selected = definition.tools_policy().map(<[String]>::to_vec);
        let excluded =
            crate::extension::delegated_tool_denials(definition.disallowed_tools_policy().to_vec());
        map_runtime!(self, |runtime| runtime.tool_policy(selected, excluded))
    }

    pub(crate) fn validate_turn_policy(
        &self,
        policy: &crate::core::turn::TurnToolPolicy,
    ) -> Result<(), crate::tools::ToolRuleError> {
        dispatch_runtime!(self, |runtime| runtime.validate_turn_policy(policy))
    }

    pub(crate) fn spawn_runner(
        self,
        hooks: HookRegistry,
        scope: crate::core::event::CoreEventScope,
        tool_policy: crate::core::turn::TurnToolPolicy,
    ) -> AgentRunner {
        dispatch_runtime!(self, |runtime| AgenticLoop::new(runtime, &hooks)
            .interaction_scope(scope)
            .tool_policy(tool_policy)
            .spawn_events())
    }
}

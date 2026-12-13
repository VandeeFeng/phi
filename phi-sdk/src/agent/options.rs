#[derive(Clone, Default)]
pub struct AgentOptions {
    pub no_tools: bool,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub thinking_level: Option<String>,
    pub(crate) agent_sender: Option<crate::agent::tools::AgentToolSender>,
    pub(crate) task_sender: Option<crate::agent::tools::task::TaskToolSender>,
    pub(crate) bash_sender:
        Option<tokio::sync::mpsc::UnboundedSender<crate::harness::instance::bash::BashRequest>>,
    pub(crate) memory: crate::extension::memory::MemorySession,
}

pub const AVAILABLE_TOOLS_PLACEHOLDER: &str = "{{AVAILABLE_TOOLS}}";
pub const TOOL_GUIDELINES_PLACEHOLDER: &str = "{{TOOL_GUIDELINES}}";

pub const SYSTEM_PROMPT: &str = "\
You are an expert coding assistant inside phi. Help users with coding tasks by reading, writing, editing files and running commands.

Respond in the same language the user writes to you.

Available tools:
<available_tools>
{{AVAILABLE_TOOLS}}
</available_tools>

Guidelines:
<tool_guidelines>
{{TOOL_GUIDELINES}}
</tool_guidelines>

- Be concise
- Show file paths clearly
- If you have doubts or need clarification, ask the user directly in your response. Do not guess or assume.";

pub const PLAN_MODE_PROMPT: &str = "\
Plan mode is active. The user wants planning only, not execution.

In plan mode:
- Do not edit files, overwrite files, run destructive commands, change config, install packages, commit, or otherwise modify the system.
- Use read-only exploration to understand the request, relevant files, existing patterns, and constraints.
- If requirements are unclear, ask concise clarification questions before proposing changes.
- When ready, provide a concrete implementation plan, not code changes.
- The plan should include: relevant files, recommended approach, step-by-step changes, risks or trade-offs, and verification steps.
- Keep the plan concise and executable.";

pub const COMPACTION_PROMPT: &str = "\
Summarize the conversation in <conversation> for the next model. If a previous summary is provided, preserve its relevant facts, incorporate new work, and update progress and next steps. Move completed work out of In Progress. Remove obsolete details only.

## Goal
## Constraints & Preferences
## Progress
### Done
### In Progress
### Blocked
## Key Decisions
## Next Steps
## Critical Context

Keep each section concise. Preserve exact file paths, function names, and error messages.";

pub(crate) const TURN_CHECKPOINT_PROMPT: &str = "\
Create a concise checkpoint of the user's request and progress in <conversation>. These messages precede later work which will be kept separately.

## Original Request
## Progress So Far
## Context Needed to Continue

Preserve exact requirements, decisions, paths, and errors needed to understand later work. Summarize only what is present; do not infer or recreate later messages.";

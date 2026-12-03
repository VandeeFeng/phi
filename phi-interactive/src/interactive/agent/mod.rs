//! Main/child Agent event projection, prompt interaction and active-view navigation.
//! Attachments supply canonical observations; this module never executes or persists Agents.

mod events;
mod prompt;
mod subagent;

pub(super) use events::drain_agent_events;
pub(super) use prompt::{
    directed_agent_invocation, edit_queued_messages, project_hook_notice, project_session_notices,
    submit_prompt,
};
pub(crate) use subagent::SubagentProjection;
#[cfg(test)]
pub(super) use subagent::handle_subagent_key;
pub(super) use subagent::{ActiveSubagentAction, handle_active_subagent_input};

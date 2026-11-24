//! Application UI components: conversation, input, pickers, panels and interaction prompts.
//! Reusable widget mechanics belong to phi-tui; committed business facts belong to application runtime/SDK.

pub(super) mod blocks;
mod completion;
pub(super) mod conversation;
pub(super) mod footer;
pub(crate) mod format;
pub(super) mod input;
pub(super) mod mentions;
pub(super) mod panel;
pub(super) mod permission;
pub(super) mod picker;
pub(super) mod status;
pub(super) mod workflow;

//! Application Session management and live bindings.

mod binding;
pub(super) mod lifecycle;
pub(crate) mod manager;

pub(crate) use lifecycle::{AcceptedTransition, NewSessionOptions, SessionActivation};

pub(crate) use binding::AgentSessionSnapshot;
pub(super) use binding::RuntimeConfigurationSeed;
#[cfg(test)]
pub(crate) use binding::WorkflowCapture;
pub(super) use binding::WorkflowTool;
#[cfg(test)]
pub(super) use binding::tests;
pub(crate) use binding::{
    AgentCapabilities, AgentSession, AgentSessionRecovery, ExtensionKeybindingResult,
    RuntimeDeclarations, RuntimeView, SessionInteractionAnswer, SessionNotices, SessionSubmission,
    WorkflowView,
};

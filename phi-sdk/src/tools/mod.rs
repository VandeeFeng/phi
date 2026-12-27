mod catalog;
mod declaration;
mod display;
mod policy;

pub use catalog::ToolInfo;
pub(crate) use catalog::{
    DEFAULT_TOOL_SEARCH_LIMIT, McpDiscovery, ScriptToolResult, ToolAuthority, ToolAuthorization,
    ToolCatalogBuilder, ToolExecutionMode, ToolMetadata, ToolOwner, ToolPromptMetadata,
    ToolRegistration, ToolRegistry, ToolResultFinalizeContext, ToolResultFinalizer, ToolSet,
    ToolTurnEnd,
};
pub(crate) use policy::{canonical_tool_name, is_schema_declarable};

pub use crate::core::event::ToolDiffChange;
pub use crate::core::event::ToolDiffChangeKind;
pub use crate::core::event::ToolDiffDetails;
pub use crate::core::event::ToolDiffHunk;
pub use crate::core::event::{
    NestedArgumentOmission, NestedCallStatus, NestedCalls, NestedToolCall, ToolOutputDetails,
    ToolOutputTruncation, ToolResultDetails,
};
pub use declaration::ToolDeclarationExecution;
pub use declaration::ToolDeclarationMetadata;
pub use declaration::{PortableDynamicTool, ToolDeclaration};
pub use display::ToolDisplay;
pub use display::ToolDisplayFormatter;
pub use display::ToolDisplayRegistry;
pub use policy::ToolExposure;
pub use policy::ToolPolicy;
pub use policy::{ToolRule, ToolRuleError, ToolRules};
pub use rig::tool::{IntoToolOutput, ToolExecutionError, ToolOutput, ToolResult};

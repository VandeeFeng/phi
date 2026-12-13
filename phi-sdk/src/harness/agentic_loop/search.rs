use super::runner::RoundControl;
use crate::tools::{
    DEFAULT_TOOL_SEARCH_LIMIT, McpDiscovery, ToolAuthorization, ToolMetadata, ToolOwner,
    ToolPromptMetadata, ToolRegistration, ToolRegistry,
};
use crate::transcript::{Transcript, TranscriptEntryKind};
use rig::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;

pub(super) const LOAD_EVENT: &str = "tools_loaded";

#[derive(Clone)]
pub(super) struct ToolSearchHost {
    pub(super) tools: ToolRegistry,
    pub(super) control: RoundControl,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchInput {
    query: String,
    limit: Option<usize>,
    namespace: Option<String>,
}

pub(crate) fn registration() -> ToolRegistration {
    let tool = DynamicTool::new_with_context(
        rig::message::ToolName::new("ToolSearch").expect("valid tool name"),
        "Search deferred and Codemode tool metadata with BM25 and load matching tools for the next model request. Use this to discover MCP tools. Loaded tools remain declared on this history branch; loading grants no invocation permission.",
        json!({
            "type":"object",
            "properties":{
                "query":{"type":"string","description":"Capabilities to search for"},
                "limit":{"type":"integer","minimum":1,"description":"Maximum matches; defaults to 8"},
                "namespace":{"type":"string","description":"Optional namespace. Specify an MCP server to discover tools not yet cached."}
            },
            "required":["query"],
            "additionalProperties":false
        }),
        |context: &mut rig::tool::ToolContext, input| {
            Box::pin(async move {
                let host = context
                    .scope::<ToolSearchHost>()
                    .ok_or_else(|| ToolExecutionError::other("tool search host is unavailable"))?;
                let input: SearchInput = serde_json::from_value(input)
                    .map_err(|error| ToolExecutionError::other(error.to_string()))?;
                if input.query.trim().is_empty() {
                    return Err(ToolExecutionError::other("query must not be empty"));
                }
                let limit = input.limit.unwrap_or(DEFAULT_TOOL_SEARCH_LIMIT);
                if limit == 0 {
                    return Err(ToolExecutionError::other(
                        "limit must be a positive integer",
                    ));
                }
                let tools = host
                    .tools
                    .discovery_registry(
                        input
                            .namespace
                            .as_deref()
                            .map_or(McpDiscovery::Cached, McpDiscovery::Namespace),
                    )
                    .await
                    .map_err(|error| ToolExecutionError::other(error.to_string()))?;
                let matches = tools.search_tools(
                    &tools.searchable_declarations(),
                    &input.query,
                    input.namespace.as_deref(),
                    limit,
                );
                if matches.is_empty() {
                    return Ok(ToolOutput::text(if input.namespace.is_none() {
                        "No matching deferred tools found in available metadata. Specify an MCP server namespace to discover uncached tools."
                    } else {
                        "No matching deferred tools found."
                    }));
                }
                host.control
                    .load_tools(
                        matches
                            .iter()
                            .map(|tool| (tool.name.clone(), tools.tool_load_scope(&tool.name)))
                            .collect(),
                    )
                    .await
                    .map_err(ToolExecutionError::other)?;
                Ok(ToolOutput::text(format!(
                    "Loaded {} tools. Available from the next model request:\n{}",
                    matches.len(),
                    matches
                        .iter()
                        .map(|tool| format!(
                            "- {}: {}",
                            tool.name,
                            tool.description.lines().next().unwrap_or_default()
                        ))
                        .collect::<Vec<_>>()
                        .join("\n")
                )))
            })
        },
    );
    ToolRegistration::phi_dynamic(
        tool,
        "builtin",
        ToolOwner::Phi,
        ToolMetadata::sequential(
            ToolPromptMetadata::new("Search and load deferred tools").with_guidelines([
                "Use ToolSearch to discover and load deferred tools before calling them directly.",
            ]),
        )
        .with_authorization(ToolAuthorization::Invocation)
        .with_builtin_defaults(),
    )
}

pub(super) fn read_loaded_tools(transcript: &Transcript) -> BTreeMap<String, Option<String>> {
    let mut loaded = BTreeMap::new();
    for entry in transcript.current_branch() {
        if let TranscriptEntryKind::Event { name, data } = &entry.kind
            && name == LOAD_EVENT
            && let Ok(tools) = serde_json::from_value::<Vec<String>>(data["tools"].clone())
        {
            let namespace = data["namespace"].as_str().map(str::to_owned);
            for tool in tools {
                loaded.insert(tool, namespace.clone());
            }
        }
    }
    loaded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolCatalogBuilder;

    #[tokio::test]
    async fn invalid_searches_and_empty_catalog_do_not_request_loading() {
        let mut catalog = ToolCatalogBuilder::new(false);
        catalog.register(registration());
        let tools = catalog
            .build()
            .unwrap()
            .with_policy(Some(vec!["ToolSearch".into()]), Vec::new());
        let (control, mut requests) = RoundControl::channel();
        for input in [
            json!({"query":" "}),
            json!({"query":"probe","limit":0}),
            json!({"query":"probe","limit":-1}),
            json!({"query":"probe","limit":1.5}),
            json!({"query":"probe","namespace":1}),
            json!({"query":"probe","unknown":true}),
        ] {
            let context =
                rig::tool::ToolContext::new().with_scope(std::sync::Arc::new(ToolSearchHost {
                    tools: tools.clone(),
                    control: control.clone(),
                }));
            let result = tools.call("ToolSearch", &input.to_string(), context).await;
            assert!(result.is_ok_and(|output| !output.result.is_success()));
        }
        let context =
            rig::tool::ToolContext::new().with_scope(std::sync::Arc::new(ToolSearchHost {
                tools: tools.clone(),
                control,
            }));
        let result = tools
            .call("ToolSearch", r#"{"query":"missing"}"#, context)
            .await
            .unwrap();
        assert!(result.result.is_success());
        assert!(requests.try_recv().is_err());
        assert!(!tools.is_script_callable("ToolSearch"));
    }

    #[test]
    fn loading_survives_compaction_without_crossing_branch_boundaries() {
        let mut transcript = Transcript::new();
        transcript.append_user_message("root");
        let root = transcript.leaf_id.clone().unwrap();
        transcript.append_entry(TranscriptEntryKind::Event {
            name: LOAD_EVENT.into(),
            data: json!({"tools":["first","first"]}),
        });
        transcript.append_entry(TranscriptEntryKind::Event {
            name: LOAD_EVENT.into(),
            data: json!({"tools":false}),
        });
        transcript.append_user_message("retained");
        let retained = transcript.leaf_id.clone().unwrap();
        transcript.compress("summary".into(), &retained).unwrap();
        let compacted = transcript.leaf_id.clone().unwrap();
        assert_eq!(
            read_loaded_tools(&transcript),
            [("first".into(), None)].into()
        );
        transcript.select_branch(Some(&root)).unwrap();
        assert!(read_loaded_tools(&transcript).is_empty());
        transcript.append_entry(TranscriptEntryKind::Event {
            name: LOAD_EVENT.into(),
            data: json!({"tools":["second"],"namespace":"fixture"}),
        });
        assert_eq!(
            read_loaded_tools(&transcript),
            [("second".into(), Some("fixture".into()))].into()
        );
        let mut restored: Transcript =
            serde_json::from_value(serde_json::to_value(transcript).unwrap()).unwrap();
        restored.select_branch(Some(&compacted)).unwrap();
        assert_eq!(
            read_loaded_tools(&restored),
            [("first".into(), None)].into()
        );
    }
}

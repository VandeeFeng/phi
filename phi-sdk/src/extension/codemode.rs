use crate::core::event::{
    NestedArgumentOmission, NestedCallStatus, NestedCalls, NestedToolCall, ToolResultDetails,
};
use crate::tools::{
    DEFAULT_TOOL_SEARCH_LIMIT, ToolAuthorization, ToolMetadata, ToolOwner, ToolPromptMetadata,
    ToolRegistration, ToolRegistry,
};
use crate::transcript::{ImageSource, Transcript, TranscriptEntryKind};
use futures::future::BoxFuture;
use phi_codemode::{
    ArgumentMode, CodemodeError, CodemodeSandbox, CodemodeTool, ErrorKind, ExecuteOptions,
    ExecutionOutcome, ExecutionResult, ExecutionTimeout, LateToolCall, OutputItem, SandboxOptions,
    ToolDefinition, parse_codemode_source, render_tool_signature, to_codemode_identifier,
};
use rig::tool::{DynamicTool, ToolExecutionError, ToolOutput};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, hash_map::Entry};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const STORE_EVENT: &str = "codemode_store";
const MAX_RECORDED_CALLS: usize = 256;
const MAX_ARGUMENT_BYTES: usize = 8 * 1024;
const MAX_TOTAL_ARGUMENT_BYTES: usize = 32 * 1024;
const MAX_SUMMARY_BYTES: usize = 64 * 1024;
const DEFAULT_OUTPUT_TOKENS: usize = 10_000;
const CHARS_PER_TOKEN: usize = 4;
// Pi 1.10.0 CODEMODE_DESCRIPTION; Phi wraps the source in a JSON code field.
const DESCRIPTION: &str = r#"Run JavaScript in a sandbox: `code` is the raw body of an async function (no code fence). Tools are `await tools.<name>(args)`: the tools you are offered, and the tools and namespaces in the `codemode` section. Calls resolve to JSON values, or text for tools without an output type, and reject on failure, unless a tool with an output type resolves with a value reporting it (check its fields). Only what you `return` or `text()` comes back, so filter, join and count inside the script.
Before first use, `return await api(...)` shows APIs: a namespace (signatures, or its tool names when it is large), tools by name (with their whole documentation), or `{ query: "what you want to do", namespace? }` to search. Ask for everything you need in one call; "…" marks text cut short.
Also: `console.log()`, `image(dataUrlOrImageBlock)`, `exit()`, `store(key, value)`/`load(key)` across calls, an optional first line `// @options: {"max_output_tokens": 10000, "timeout_ms": 60000}`.
When a script does not work as described: https://codeberg.org/Vandee/phi/src/branch/main/phi-codemode/README.md."#;

pub(crate) fn registration() -> ToolRegistration {
    let tool = DynamicTool::new_with_context(
        rig::message::ToolName::new("Codemode").expect("nonempty builtin tool name"),
        DESCRIPTION,
        json!({
            "type":"object", "properties":{"code":{"type":"string","description":"Raw JavaScript source."}}, "required":["code"], "additionalProperties":false
        }),
        |context: &mut rig::tool::ToolContext, input| {
            Box::pin(async move {
                let host = context
                    .scope::<CodemodeHost>()
                    .ok_or_else(|| ToolExecutionError::other("missing Codemode host"))?;
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Input {
                    code: String,
                }
                let input: Input = serde_json::from_value(input)
                    .map_err(|error| ToolExecutionError::other(error.to_string()))?;
                let (text, details, success) = host
                    .execute(&input.code)
                    .await
                    .map_err(ToolExecutionError::other)?;
                context.insert_result(details)?;
                if success {
                    Ok(ToolOutput::text(text))
                } else {
                    Err(ToolExecutionError::other(text))
                }
            })
        },
    );
    ToolRegistration::phi_dynamic(tool, "builtin", ToolOwner::Phi,
        ToolMetadata::sequential(ToolPromptMetadata::new("Run JavaScript that calls other tools")
            .with_guidelines(["Use Codemode to batch independent tool calls (Promise.allSettled), chain them, or filter large output, instead of many separate calls."]))
            .with_authorization(ToolAuthorization::Invocation))
}

fn tool_description(tool: &ToolDefinition) -> String {
    format!("{}\n{}", tool.description, render_tool_signature(tool))
}

#[derive(Default)]
struct CallRecorder {
    calls: Vec<NestedToolCall>,
    argument_bytes: usize,
    next_id: usize,
    incomplete: bool,
}

impl CallRecorder {
    fn start(&mut self, parent: &str, name: &str, args: &Value) -> NestedToolCall {
        self.next_id += 1;
        let mut reserve = |args: &Value| {
            let bytes = serde_json::to_vec(args)
                .expect("tool arguments are JSON")
                .len();
            if bytes > MAX_ARGUMENT_BYTES {
                Err(NestedArgumentOmission::CallLimit {
                    limit_bytes: MAX_ARGUMENT_BYTES,
                })
            } else if self.argument_bytes + bytes > MAX_TOTAL_ARGUMENT_BYTES {
                Err(NestedArgumentOmission::TotalLimit {
                    limit_bytes: MAX_TOTAL_ARGUMENT_BYTES,
                })
            } else {
                self.argument_bytes += bytes;
                Ok(())
            }
        };
        let argument_omission = reserve(args).err();
        let arguments = if argument_omission.is_none() {
            Some(args.clone())
        } else if name == "Edit" {
            args.get("path")
                .and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty())
                .map(|path| json!({ "path": path }))
                .filter(|args| reserve(args).is_ok())
        } else {
            None
        };
        self.incomplete |= argument_omission.is_some();
        let call = NestedToolCall {
            id: format!("{parent}/{}", self.next_id),
            parent_tool_call_id: parent.into(),
            name: name.into(),
            arguments,
            argument_omission,
            status: NestedCallStatus::Running,
            duration_ms: 0,
            error: None,
            details: None,
        };
        if self.calls.len() < MAX_RECORDED_CALLS {
            self.calls.push(call.clone());
        } else {
            self.incomplete = true;
        }
        call
    }

    fn finish(&mut self, call: &NestedToolCall) {
        if let Some(record) = self.calls.iter_mut().find(|record| record.id == call.id) {
            *record = call.clone();
        }
    }

    fn snapshot(&self) -> Option<NestedCalls> {
        (!self.calls.is_empty() || self.incomplete).then(|| {
            let mut summary = NestedCalls {
                calls: self.calls.clone(),
                complete: !self.incomplete
                    && self
                        .calls
                        .iter()
                        .all(|call| !matches!(call.status, NestedCallStatus::Running)),
            };
            while serde_json::to_vec(&summary)
                .expect("nested calls are JSON")
                .len()
                > MAX_SUMMARY_BYTES
            {
                summary.calls.pop();
                summary.complete = false;
            }
            summary
        })
    }
}

pub(crate) type NestedCallObserver = Arc<dyn Fn(&NestedToolCall) + Send + Sync>;
type InvokeTool = dyn Fn(
        ToolRegistry,
        NestedToolCall,
        Value,
        NestedCallObserver,
    ) -> BoxFuture<'static, Result<Option<Value>, String>>
    + Send
    + Sync;
type ReadStore =
    dyn Fn() -> BoxFuture<'static, Result<BTreeMap<String, Value>, String>> + Send + Sync;
type CommitStore =
    dyn Fn(phi_codemode::StoreWrites) -> BoxFuture<'static, Result<(), String>> + Send + Sync;

#[derive(Clone)]
pub(crate) struct CodemodeHost {
    tools: ToolRegistry,
    parent: String,
    invoke: Arc<InvokeTool>,
    read_store: Arc<ReadStore>,
    commit_store: Arc<CommitStore>,
    recorder: Arc<Mutex<CallRecorder>>,
}

impl CodemodeHost {
    pub(crate) fn new(
        tools: ToolRegistry,
        parent: String,
        invoke: Arc<InvokeTool>,
        read_store: Arc<ReadStore>,
        commit_store: Arc<CommitStore>,
    ) -> Self {
        Self {
            tools,
            parent,
            invoke,
            read_store,
            commit_store,
            recorder: Arc::new(Mutex::new(CallRecorder::default())),
        }
    }

    async fn call_tool(
        &self,
        registry: ToolRegistry,
        name: &str,
        arguments: Option<Value>,
    ) -> phi_codemode::ToolResult {
        let arguments = arguments.unwrap_or_else(|| json!({}));
        let call = self
            .recorder
            .lock()
            .unwrap()
            .start(&self.parent, name, &arguments);
        let recorder = self.recorder.clone();
        (self.invoke)(
            registry,
            call,
            arguments,
            Arc::new(move |call| recorder.lock().unwrap().finish(call)),
        )
        .await
    }

    async fn execute(&self, source: &str) -> Result<(String, ToolResultDetails, bool), String> {
        let started = Instant::now();
        let source = parse_codemode_source(source).map_err(|error| error.to_string())?;
        let deadline = source
            .options
            .timeout_ms
            .map(|value| {
                started
                    .checked_add(Duration::from_millis(value))
                    .ok_or_else(|| "timeout is too large".to_string())
            })
            .transpose()?;
        let prepare = async {
            let mut host = self.clone();
            host.tools = discover_registry(&self.tools, None).await?;
            let declarations = host.tools.script_declarations();
            let tools = declarations
                .iter()
                .cloned()
                .map(|definition| {
                    let host = host.clone();
                    let name = definition.name.clone();
                    CodemodeTool::new(definition, move |arguments, _context| {
                        let host = host.clone();
                        let name = name.clone();
                        async move { host.call_tool(host.tools.clone(), &name, arguments).await }
                    })
                })
                .collect();
            let store = (self.read_store)().await?;
            let sandbox = CodemodeSandbox::new(SandboxOptions {
                cache_dir: self.tools.codemode_cache_dir(),
                tools,
                globals: discovery_globals(host.tools.clone()),
                late_tool_call: host.tools.has_script_namespaces().then(|| {
                    LateToolCall::new(move |name, arguments, _| {
                        let host = host.clone();
                        async move {
                            let (registry, name) = find_script_tool(&host.tools, &name)
                                .await?
                                .ok_or_else(|| format!("unknown tool: {name}"))?;
                            host.call_tool(registry, &name, arguments).await
                        }
                    })
                }),
                timeout: None,
                ..Default::default()
            })
            .await
            .map_err(|error| error.to_string())?;
            Ok::<_, String>((sandbox, store))
        };
        let prepared = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline.into(), prepare)
                .await
                .map_err(|_| "execution timed out during preparation".to_string())
                .and_then(|result| result),
            None => prepare.await,
        };
        let timeout_error = || CodemodeError {
            kind: ErrorKind::Timeout,
            name: None,
            message: "execution timed out".into(),
            stack: None,
        };
        let timeout_result = || ExecutionResult {
            outcome: ExecutionOutcome::Failure(timeout_error()),
            output: Vec::new(),
            calls: Vec::new(),
        };
        let mut result = match prepared {
            Ok((sandbox, store)) => {
                let remaining =
                    deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
                let result = if remaining == Some(Duration::ZERO) {
                    timeout_result()
                } else {
                    sandbox
                        .execute(
                            &source.code,
                            ExecuteOptions {
                                store,
                                timeout: remaining
                                    .map(ExecutionTimeout::After)
                                    .unwrap_or(ExecutionTimeout::Unlimited),
                                ..Default::default()
                            },
                        )
                        .await
                };
                sandbox.close().await;
                result
            }
            Err(_) if deadline.is_some_and(|deadline| Instant::now() >= deadline) => {
                timeout_result()
            }
            Err(error) => return Err(error),
        };
        if matches!(result.outcome, ExecutionOutcome::Success { .. })
            && deadline.is_some_and(|deadline| Instant::now() >= deadline)
        {
            result.outcome = ExecutionOutcome::Failure(timeout_error());
        }
        let success = matches!(result.outcome, ExecutionOutcome::Success { .. });
        let failure = match result.outcome {
            ExecutionOutcome::Success {
                value,
                store_writes,
            } => {
                (self.commit_store)(store_writes).await?;
                if let Some(value) = value {
                    result.output.push(OutputItem::Text {
                        text: value_text(&value),
                        console: false,
                    });
                }
                None
            }
            ExecutionOutcome::Failure(error) => Some(format!(
                "Script error: {:?}: {}\nTool effects are not undone.",
                error.kind,
                error.stack.as_deref().unwrap_or(&error.message)
            )),
        };
        let (output, images, mut image_offsets) = format_output(
            result.output,
            source
                .options
                .max_output_tokens
                .unwrap_or(DEFAULT_OUTPUT_TOKENS as u64) as usize,
            failure,
        )
        .await;
        let header = if success {
            "Script completed"
        } else {
            "Script failed"
        };
        let prefix = format!(
            "{header}\nWall time {:.1} seconds\nOutput:\n",
            started.elapsed().as_secs_f64()
        );
        for offset in &mut image_offsets {
            *offset += prefix.len();
        }
        Ok((
            format!("{prefix}{output}"),
            ToolResultDetails {
                nested_calls: self.recorder.lock().unwrap().snapshot(),
                images,
                image_offsets,
                ..Default::default()
            },
            success,
        ))
    }
}

pub(crate) fn read_store(transcript: &Transcript) -> BTreeMap<String, Value> {
    let mut store = BTreeMap::new();
    for entry in transcript.current_branch() {
        if let TranscriptEntryKind::Event { name, data } = &entry.kind
            && name == STORE_EVENT
        {
            if let Some(keys) = data["delete"].as_array() {
                for key in keys.iter().filter_map(Value::as_str) {
                    store.remove(key);
                }
            }
            if let Some(values) = data["set"].as_object() {
                store.extend(
                    values
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                );
            }
        }
    }
    store
}

async fn discover_registry(
    registry: &ToolRegistry,
    scope: Option<&str>,
) -> Result<ToolRegistry, String> {
    use crate::tools::McpDiscovery;
    registry
        .discovery_registry(scope.map_or(McpDiscovery::Cached, McpDiscovery::Namespace))
        .await
        .map_err(|error| error.to_string())
}

async fn find_script_tool(
    registry: &ToolRegistry,
    name: &str,
) -> Result<Option<(ToolRegistry, String)>, String> {
    if let Some(name) = registry.script_tool_name(name) {
        return Ok(Some((registry.clone(), name)));
    }
    let cached = discover_registry(registry, None).await?;
    if let Some(name) = cached.script_tool_name(name) {
        return Ok(Some((cached, name)));
    }
    discover_script_tool(registry, name).await
}

async fn discover_script_tool(
    registry: &ToolRegistry,
    name: &str,
) -> Result<Option<(ToolRegistry, String)>, String> {
    let Some(scope) = registry.script_tool_scope(name) else {
        return Ok(None);
    };
    let scoped = discover_registry(registry, Some(scope)).await?;
    Ok(scoped.script_tool_name(name).map(|name| (scoped, name)))
}

fn script_definition(registry: &ToolRegistry, name: &str) -> Option<ToolDefinition> {
    registry
        .script_declarations()
        .into_iter()
        .find(|tool| tool.name == name)
}

async fn namespace_tools(
    registry: &ToolRegistry,
    namespace: &str,
) -> Result<Vec<ToolDefinition>, String> {
    let registry = discover_registry(registry, Some(namespace)).await?;
    Ok(registry
        .script_declarations()
        .into_iter()
        .filter(|tool| registry.tool_in_namespace(&tool.name, namespace))
        .collect())
}

async fn search_script_tools(
    registry: &ToolRegistry,
    query: &str,
    scope: Option<&str>,
    limit: usize,
) -> Result<Vec<ToolDefinition>, String> {
    let registry = discover_registry(registry, scope).await?;
    Ok(registry.search_tools(&registry.script_declarations(), query, scope, limit))
}

fn namespace_option(options: &Value) -> Result<Option<&str>, String> {
    options
        .get("namespace")
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| "namespace must be a string".into())
        })
        .transpose()
}

const API_NAMESPACE_CHARS: usize = 6_000;
const API_ANSWER_CHARS: usize = 16_000;

async fn lookup_api(registry: &ToolRegistry, args: &[Value]) -> Result<String, String> {
    let args = args.iter().flat_map(|arg| {
        arg.as_array()
            .map_or_else(|| std::slice::from_ref(arg), Vec::as_slice)
    });
    let mut answer = String::new();
    for arg in args {
        let block = if let Some(name) = arg.as_str() {
            let cached = discover_registry(registry, None).await?;
            let qualified = name.strip_prefix("mcp__").unwrap_or(name);
            if cached.has_namespace(name) {
                api_namespace(&cached, name).await?
            } else if let Some(resolved) = cached.script_tool_name(name) {
                api_tool(&cached, &resolved)
            } else if let Some((namespace, member)) = qualified
                .split_once('.')
                .or_else(|| qualified.split_once("__"))
                .filter(|(namespace, _)| cached.has_namespace(namespace))
            {
                let scoped = discover_registry(&cached, Some(namespace)).await?;
                scoped
                    .script_member(namespace, member)
                    .and_then(|resolved| script_definition(&scoped, &resolved))
                    .map_or_else(
                        || format!("// No tool named {name:?}."),
                        |tool| api_signature(&tool, true),
                    )
            } else if let Some((scoped, name)) = discover_script_tool(&cached, name).await? {
                api_tool(&scoped, &name)
            } else {
                format!("// No tool or namespace named {name:?}.")
            }
        } else if arg.is_object() {
            let scope = namespace_option(arg)?;
            if let Some(query) = arg.get("query") {
                let query = query
                    .as_str()
                    .filter(|query| !query.trim().is_empty())
                    .ok_or("query must be a non-empty string")?;
                let limit = search_limit(arg)?;
                let tools = search_script_tools(registry, query, scope, limit).await?;
                if tools.is_empty() {
                    "// No matching tools in available metadata.".into()
                } else {
                    tools
                        .iter()
                        .map(|tool| api_signature(tool, false))
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            } else if let Some(scope) = scope {
                api_namespace(registry, scope).await?
            } else {
                return Err(
                    "api() expects names, { namespace }, or { query, namespace?, limit? }".into(),
                );
            }
        } else {
            return Err("api() expects tool or namespace names, or search options".into());
        };
        if !answer.is_empty() {
            answer.push_str("\n\n");
        }
        let remaining = API_ANSWER_CHARS.saturating_sub(answer.chars().count());
        if block.chars().count() > remaining {
            answer.extend(block.chars().take(remaining));
            answer.push_str("\n// …");
            break;
        }
        answer.push_str(&block);
    }
    if answer.is_empty() {
        answer.push_str("// Pass a tool or namespace name, or { query, namespace? }.");
    }
    Ok(answer)
}

async fn api_namespace(registry: &ToolRegistry, namespace: &str) -> Result<String, String> {
    let tools = namespace_tools(registry, namespace).await?;
    if tools.is_empty() {
        return Ok(format!("// No available tools under {namespace:?}."));
    }
    let mut answer = format!("// {namespace:?}\n");
    for tool in &tools {
        let signature = api_signature(tool, false);
        if answer.chars().count() + signature.chars().count() > API_NAMESPACE_CHARS {
            return Ok(format!(
                "// Tools under {namespace:?} (pass names to api):\n// {}",
                tools
                    .iter()
                    .map(|tool| to_codemode_identifier(&tool.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        answer.push_str(&signature);
        answer.push('\n');
    }
    Ok(answer)
}

fn api_tool(registry: &ToolRegistry, name: &str) -> String {
    script_definition(registry, name).map_or_else(String::new, |tool| api_signature(&tool, true))
}

fn api_signature(tool: &ToolDefinition, full: bool) -> String {
    let line_limit = if full { usize::MAX } else { 1 };
    let comments = tool
        .description
        .lines()
        .take(line_limit)
        .map(|line| format!("// {line}\n"))
        .collect::<String>();
    format!("{comments}tools.{}", render_tool_signature(tool))
}

fn search_limit(options: &Value) -> Result<usize, String> {
    match options.get("limit") {
        Some(value) => value
            .as_u64()
            .and_then(|limit| usize::try_from(limit).ok())
            .filter(|limit| *limit > 0)
            .ok_or_else(|| "limit must be a positive integer".into()),
        None => Ok(DEFAULT_TOOL_SEARCH_LIMIT),
    }
}

fn discovery_globals(registry: ToolRegistry) -> Vec<CodemodeTool> {
    ["api", "searchTools", "describeTool", "describeNamespace"].into_iter().map(|name| {
        let registry = registry.clone();
        CodemodeTool::new(ToolDefinition { name: name.into(), ..Default::default() }, move |args, _| {
            let registry = registry.clone();
            async move {
                let args = args.as_ref().and_then(Value::as_array).ok_or("expected arguments")?;
                if name == "api" {
                    return lookup_api(&registry, args).await.map(|result| Some(Value::String(result)));
                }
                let query = args.first().and_then(Value::as_str).ok_or("expected a string")?;
                match name {
                    "describeTool" => Ok(find_script_tool(&registry, query).await?
                        .and_then(|(registry, name)| script_definition(&registry, &name))
                        .map(|tool| Value::String(tool_description(&tool)))),
                    "describeNamespace" => {
                        let names = namespace_tools(&registry, query).await?.iter()
                            .map(|tool| to_codemode_identifier(&tool.name)).collect::<Vec<_>>();
                        Ok((!names.is_empty()).then(|| json!({"name":query,"tools":names})))
                    }
                    _ => {
                        let options = args.get(1).filter(|value| !value.is_null());
                        if options.is_some_and(|value| !value.is_object()) { return Err("search options must be an object".into()); }
                        let options = options.unwrap_or(&Value::Null);
                        let limit = search_limit(options)?;
                        let scope = namespace_option(options)?;
                        let entries = search_script_tools(&registry, query, scope, limit).await?.iter()
                            .map(|tool| json!({"name":to_codemode_identifier(&tool.name),"description":tool_description(tool)})).collect::<Vec<_>>();
                        Ok(Some(json!(entries)))
                    }
                }
            }
        }).with_arguments(ArgumentMode::Spread)
    }).collect()
}

fn value_text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

async fn save_output(bytes: &[u8], extension: &str) -> Result<std::path::PathBuf, std::io::Error> {
    use tokio::io::AsyncWriteExt;
    let path = std::env::temp_dir().join(format!(
        "phi-codemode-{}.{}",
        uuid::Uuid::new_v4(),
        extension
    ));
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&path).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    Ok(path)
}

async fn format_output(
    items: Vec<OutputItem>,
    max_tokens: usize,
    failure: Option<String>,
) -> (String, Vec<ImageSource>, Vec<usize>) {
    use base64::Engine;
    let text_count = items
        .iter()
        .filter(|item| matches!(item, OutputItem::Text { console: false, .. }))
        .count();
    let mut index = 0;
    let mut console = Vec::new();
    let mut ordered = Vec::new();
    for item in items {
        match item {
            OutputItem::Text {
                text,
                console: true,
            } => console.push(text),
            OutputItem::Text {
                text,
                console: false,
            } => {
                index += 1;
                let text = if text_count > 1 {
                    format!("==> text {index}/{text_count} <==\n{text}")
                } else {
                    text
                };
                ordered.push(OutputItem::Text {
                    text,
                    console: false,
                });
            }
            item @ OutputItem::Image { .. } => ordered.push(item),
        }
    }
    if !console.is_empty() {
        let text = format!(
            "<console_output>\n{}\n</console_output>",
            console.join("\n")
        );
        ordered.push(OutputItem::Text {
            text,
            console: false,
        });
    }
    if let Some(text) = failure {
        ordered.push(OutputItem::Text {
            text: format!("<script_error>\n{text}\n</script_error>"),
            console: false,
        });
    }
    let combined = ordered
        .iter()
        .filter_map(|item| match item {
            OutputItem::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let budget = max_tokens.saturating_mul(CHARS_PER_TOKEN);
    if combined.chars().count() > budget {
        let spilled = save_output(combined.as_bytes(), "txt").await;
        let head = combined.chars().take(budget / 2).collect::<String>();
        let tail = combined
            .chars()
            .rev()
            .take(budget - budget / 2)
            .collect::<String>()
            .chars()
            .rev()
            .collect::<String>();
        let mut text = format!("{head}\n… output truncated …\n{tail}");
        match spilled {
            Ok(path) => text.push_str(&format!("\n[Full output: {}]", path.display())),
            Err(error) => text.push_str(&format!("\n[Could not save full output: {error}]")),
        }
        ordered.retain(|item| matches!(item, OutputItem::Image { .. }));
        ordered.insert(
            0,
            OutputItem::Text {
                text,
                console: false,
            },
        );
    }
    let mut output = String::new();
    let mut images = Vec::new();
    let mut image_offsets = Vec::new();
    let mut image_labels = HashMap::new();
    for item in ordered {
        if !output.is_empty() {
            output.push('\n');
        }
        match item {
            OutputItem::Text { text, .. } => output.push_str(&text),
            OutputItem::Image { data, mime_type } => {
                let extension = match mime_type.as_str() {
                    "image/png" => "png",
                    "image/jpeg" => "jpg",
                    "image/gif" => "gif",
                    "image/webp" => "webp",
                    _ => unreachable!("sandbox validates image MIME"),
                };
                let label = match image_labels.entry(data.clone()) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let label = match base64::engine::general_purpose::STANDARD.decode(&data) {
                            Ok(bytes) => match save_output(&bytes, extension).await {
                                Ok(path) => format!("[Image saved to {}]", path.display()),
                                Err(error) => format!("[Image could not be saved: {error}]"),
                            },
                            Err(error) => format!("[Image could not be saved: {error}]"),
                        };
                        entry.insert(label)
                    }
                };
                output.push_str(label);
                image_offsets.push(output.len());
                images.push(ImageSource::Base64 {
                    data: data.into(),
                    mime_type: mime_type.into(),
                });
            }
        }
    }
    (output, images, image_offsets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolCatalogBuilder, ToolRegistry};

    #[tokio::test]
    async fn codemode_execution_uses_configured_cache_policy() {
        let root = std::path::PathBuf::from("/tmp").join(format!(
            "phi-codemode-cache-policy-{}",
            uuid::Uuid::new_v4()
        ));
        let directory = root.join("custom");
        for cache in [json!(false), json!(directory)] {
            let config = serde_json::from_value(json!({"cache": cache})).unwrap();
            let registry = discovery_registry([]).with_codemode_config(config);
            let expected = if cache == false {
                None
            } else {
                Some(directory.clone())
            };
            assert_eq!(registry.codemode_cache_dir(), expected);
            let host = CodemodeHost::new(
                registry,
                "parent".into(),
                Arc::new(|_, _, _, _| Box::pin(async { panic!("no tools expected") })),
                Arc::new(|| Box::pin(async { Ok(BTreeMap::new()) })),
                Arc::new(|_| Box::pin(async { Ok(()) })),
            );
            let (output, _, success) = host.execute("return 2;").await.unwrap();
            assert!(success, "{output}");
            assert_eq!(directory.join("modules").is_dir(), expected.is_some());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn codemode_deadline_covers_store_preparation() {
        let sandbox = CodemodeSandbox::new(SandboxOptions::default())
            .await
            .unwrap();
        sandbox.close().await;
        for (delay, code) in [
            (350, "return 1;"),
            (60, "return await tools.renamed_probe({});"),
        ] {
            let host = CodemodeHost::new(
                discovery_registry([]),
                "parent".into(),
                Arc::new(|_, _, _, _| {
                    Box::pin(async {
                        tokio::time::sleep(Duration::from_millis(75)).await;
                        Ok(Some(json!(1)))
                    })
                }),
                Arc::new(move || {
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        Ok(BTreeMap::new())
                    })
                }),
                Arc::new(|_| Box::pin(async { panic!("timed out scripts must not commit") })),
            );
            let (text, _, success) = host
                .execute(&format!("// @options: {{\"timeout_ms\":100}}\n{code}"))
                .await
                .unwrap();
            assert!(!success, "{text}");
            assert!(text.contains("Timeout"), "{text}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codemode_does_not_wait_for_unrelated_mcp() {
        use crate::extension::mcp::{
            McpClientManager,
            config::{McpServerConfig, McpSettings},
        };
        let config: McpServerConfig = serde_json::from_value(json!({
            "command": "sh", "args": ["-c", "exec sleep 0.35"], "exposure": "deferred"
        }))
        .unwrap();
        let manager = McpClientManager::load_with_settings(
            &HashMap::from([("deadline-probe".into(), config)]),
            McpSettings::default(),
        )
        .unwrap();
        let host = CodemodeHost::new(
            discovery_registry([]).with_mcp_manager(Some(manager.clone())),
            "parent".into(),
            Arc::new(|_, _, _, _| Box::pin(async { panic!("no tools expected") })),
            Arc::new(|| Box::pin(async { Ok(Default::default()) })),
            Arc::new(|_| Box::pin(async { Ok(()) })),
        );
        let (text, _, success) = host.execute("return 1;").await.unwrap();
        assert!(success, "{text}");
        assert!(text.ends_with("1"), "{text}");
        assert!(matches!(
            manager.status_entries().await[0].state,
            crate::extension::mcp::McpConnectionState::Idle
        ));
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn failure_diagnostics_follow_console_and_survive_truncation() {
        for max_tokens in [120, DEFAULT_OUTPUT_TOKENS] {
            let (output, images, offsets) = format_output(
                vec![
                    OutputItem::Text {
                        text: "x".repeat(2000),
                        console: false,
                    },
                    OutputItem::Text {
                        text: "y".repeat(2000),
                        console: true,
                    },
                ],
                max_tokens,
                Some(
                    "Script error: Script: diagnostic-marker\nTool effects are not undone.".into(),
                ),
            )
            .await;
            assert!(images.is_empty());
            assert!(offsets.is_empty());
            let truncated = max_tokens == 120;
            assert_eq!(output.contains("output truncated"), truncated);
            assert!(output.contains("Script error:"), "{output}");
            assert!(output.contains("diagnostic-marker"), "{output}");
            assert!(output.contains("<script_error>\nScript error:"), "{output}");
            assert!(
                output.contains("Tool effects are not undone.\n</script_error>"),
                "{output}"
            );
            let path = output.lines().find_map(|line| {
                line.strip_prefix("[Full output: ")
                    .and_then(|line| line.strip_suffix(']'))
            });
            assert_eq!(path.is_some(), truncated);
            let full = path
                .map(|path| std::fs::read_to_string(path).unwrap())
                .unwrap_or_else(|| output.clone());
            assert!(full.find("</console_output>").unwrap() < full.find("<script_error>").unwrap());
            assert!(full.ends_with("</script_error>"));
            assert!(!full.contains("==> text"));
            if let Some(path) = path {
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    #[test]
    fn nested_edit_keeps_path_when_arguments_exceed_budget() {
        for (used_bytes, edit_bytes, reason) in [
            (
                0,
                MAX_ARGUMENT_BYTES,
                NestedArgumentOmission::CallLimit {
                    limit_bytes: MAX_ARGUMENT_BYTES,
                },
            ),
            (
                MAX_TOTAL_ARGUMENT_BYTES - 64,
                64,
                NestedArgumentOmission::TotalLimit {
                    limit_bytes: MAX_TOTAL_ARGUMENT_BYTES,
                },
            ),
        ] {
            let mut recorder = CallRecorder {
                argument_bytes: used_bytes,
                ..CallRecorder::default()
            };
            let args = json!({
                "path": "src/render/surface.cpp",
                "edits": [{"old_text": "old", "new_text": "x".repeat(edit_bytes)}],
            });
            let mut call = recorder.start("script", "Edit", &args);
            call.status = NestedCallStatus::Ok;
            recorder.finish(&call);
            let summary = recorder.snapshot().unwrap();
            assert_eq!(
                summary.calls[0].arguments,
                Some(json!({"path": "src/render/surface.cpp"}))
            );
            assert_eq!(summary.calls[0].argument_omission, Some(reason));
            assert!(!summary.complete);
        }
    }

    #[test]
    fn nested_summary_has_a_serialized_byte_limit() {
        for marker in ["a", "界", "\\\"\n"] {
            let mut recorder = CallRecorder::default();
            for _ in 0..MAX_RECORDED_CALLS {
                let mut call = recorder.start("parent", "tool", &json!({}));
                call.status = NestedCallStatus::Error;
                call.error = Some(marker.repeat(500));
                recorder.finish(&call);
            }
            let summary = recorder.snapshot().unwrap();
            assert!(serde_json::to_vec(&summary).unwrap().len() <= MAX_SUMMARY_BYTES);
            assert!(!summary.complete);
            assert!(summary.calls.iter().all(|call| call.details.is_none()));
        }
    }

    fn discovery_registry(extra_tools: impl IntoIterator<Item = ToolRegistration>) -> ToolRegistry {
        let mut catalog = ToolCatalogBuilder::new(false);
        catalog.register(registration());
        for (name, namespace) in [("other_probe", "other"), ("hidden_probe", "fixture")] {
            catalog.register(
                ToolRegistration::phi_dynamic(
                    DynamicTool::new(
                        rig::message::ToolName::new(name).unwrap(),
                        "Search fixture documents",
                        json!({"type":"object"}),
                        |_args| Box::pin(async { Ok(ToolOutput::text("result")) }),
                    ),
                    "test",
                    ToolOwner::Phi,
                    ToolMetadata::default().with_authorization(ToolAuthorization::Invocation),
                )
                .with_namespace(namespace),
            );
        }
        catalog.register(
            ToolRegistration::phi_dynamic(
                DynamicTool::new(
                    rig::message::ToolName::new("renamed_probe").unwrap(),
                    "Search fixture documents",
                    json!({"type":"object","properties":{"query":{"type":"string"}}}),
                    |_args| Box::pin(async { Ok(ToolOutput::text("result")) }),
                ),
                "test",
                ToolOwner::Phi,
                ToolMetadata::default()
                    .with_exposure(crate::tools::ToolExposure::Deferred)
                    .with_authorization(ToolAuthorization::Invocation),
            )
            .with_namespace("fixture"),
        );
        for tool in extra_tools {
            catalog.register(tool);
        }
        catalog
            .build()
            .unwrap()
            .with_policy(None, vec!["hidden_probe".into()])
            .with_codemode_config(crate::config::CodemodeConfig {
                cache: crate::config::CodemodeCache::Enabled(false),
                ..Default::default()
            })
    }

    #[tokio::test]
    async fn codemode_prompt_lists_namespaces_and_budgets_only_script_tools() {
        use crate::tools::{PortableDynamicTool, ToolDeclaration, ToolExposure};
        let registry = discovery_registry([
            ToolDeclaration::dynamic(PortableDynamicTool::new(
                "script_probe",
                "Read a fixture",
                json!({"type":"object"}),
                |_| Box::pin(async { Ok(ToolOutput::text("result")) }),
            ))
            .exposure(ToolExposure::Codemode)
            .registration(),
            ToolDeclaration::dynamic(PortableDynamicTool::new(
                "deferred_probe",
                "Read a fixture",
                json!({"type":"object"}),
                |_| Box::pin(async { Ok(ToolOutput::text("result")) }),
            ))
            .exposure(ToolExposure::Deferred)
            .registration(),
        ]);
        let namespaces = "Namespaces of tools scripts can call; a namespace is not a tool, api(\"<namespace>\") shows its tools:\n- fixture";
        let fallback = format!("Tools scripts can call: script_probe\n{namespaces}");
        assert_eq!(
            registry.codemode_prompt().await.as_deref(),
            Some(fallback.as_str())
        );
        let sample = "### `script_probe`\nRead a fixture\n\ncodemode tool declaration:\n```ts\ndeclare const tools: { script_probe(args: { [key: string]: unknown; }): Promise<string>; };\n```";
        let cost = sample.encode_utf16().count().div_ceil(4);
        for (budget, expected) in [
            (cost - 1, fallback),
            (cost, format!("\n{sample}\n\n{namespaces}")),
            (3000, format!("\n{sample}\n\n{namespaces}")),
        ] {
            let registry = registry
                .clone()
                .with_codemode_config(crate::config::CodemodeConfig {
                    inline_budget: budget,
                    ..Default::default()
                });
            assert_eq!(
                registry.codemode_prompt().await.as_deref(),
                Some(expected.as_str())
            );
            let names = registry.script_declarations();
            assert_eq!(names.len(), 4);
            for name in [
                "script_probe",
                "deferred_probe",
                "renamed_probe",
                "other_probe",
            ] {
                assert!(names.iter().any(|tool| tool.name == name), "{name}");
            }
        }
        assert!(
            registry
                .with_policy(None, vec!["Codemode".into()])
                .codemode_prompt()
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn codemode_namespace_discovery_does_not_infer_server_from_tool_name() {
        let registry = discovery_registry([]);
        let sandbox = CodemodeSandbox::new(SandboxOptions {
            globals: discovery_globals(registry.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
        let result = sandbox
            .execute(
                r#"
                const namespace = await describeNamespace('fixture');
                const options = {namespace:'fixture', limit:1};
                const matches = await searchTools('documents', options);
                const hidden = await describeTool('hidden_probe');
                const known = await describeTool('renamed_probe');
                const lookup = await api('renamed_probe', {namespace:'fixture'}, {query:'documents', ...options});
                const agrees = lookup.split('tools.renamed_probe(args:').length === 4
                    && !lookup.includes('tools.hidden_probe') && !lookup.includes('tools.other_probe');
                let rejected = 0;
                for (const options of [{limit:0},{limit:-1},{limit:1.5},{namespace:1},[]]) {
                    try { await searchTools('documents', options); } catch { rejected++; }
                }
                return {namespace, matches:matches.map(tool => tool.name), hidden:hidden === undefined, known:known.includes('query'), agrees, rejected};
                "#,
                ExecuteOptions::default(),
            )
            .await;
        let ExecutionOutcome::Success { value, .. } = result.outcome else {
            panic!("discovery script failed");
        };
        assert_eq!(
            value,
            Some(
                json!({"namespace":{"name":"fixture","tools":["renamed_probe"]},"matches":["renamed_probe"],"hidden":true,"known":true,"agrees":true,"rejected":5})
            )
        );
        sandbox.close().await;
    }
}

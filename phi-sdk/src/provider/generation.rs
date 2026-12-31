use super::{ProviderApi, ProviderHistoryPolicy};
use crate::config::{OpenAiReasoningConfig, TelemetryGuard};
use crate::models::ModelDescriptor;
use crate::transcript::{
    AgentMessage, AssistantExecution, ContentBlock, ImageSource, ReasoningMetadata,
    ReasoningMetadataContent, ReplayMetadata,
};
use base64::Engine;
use compact_str::CompactString;
use futures::StreamExt;
use rig::completion::{
    AssistantContent, CacheRetention, CompletionRequest, CompletionResponse, Message,
};
use rig::driver::DynModel;
use rig::error::ProviderError as CompletionError;
use rig::message::{
    AssistantMessage, DocumentSourceKind, Image, ImageMediaType, MimeType, Origin, Reasoning,
    ToolCall, ToolFunction, ToolName,
};
use rig::operation::Completion;
use rig::streaming::{CompletionStream as StreamingCompletionResponse, Item, StreamEvent};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use crate::messages::{GenerationSettings, MessageError, MessageErrorKind, ModelSelection};
use crate::models::ThinkingLevel;

mod guard;
pub(crate) use guard::{GuardScope, guard_model_input, telemetry_block_failure};

pub(crate) struct RequestMessage {
    pub(crate) message: Message,
    pub(crate) guard_scope: GuardScope,
}

impl RequestMessage {
    pub(crate) fn inspect(message: Message) -> Self {
        Self {
            message,
            guard_scope: GuardScope::IncludeContent,
        }
    }
}

impl From<Message> for RequestMessage {
    fn from(message: Message) -> Self {
        Self {
            message,
            guard_scope: GuardScope::Standard,
        }
    }
}

pub(crate) trait GenerationModel: Send + Sync {
    fn completion(
        &self,
        request: CompletionRequest,
    ) -> impl Future<Output = Result<CompletionResponse, CompletionError>> + Send;

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> impl Future<Output = Result<StreamingCompletionResponse, CompletionError>> + Send;
}

impl GenerationModel for DynModel<Completion> {
    async fn completion(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, CompletionError> {
        self.call(request).await
    }

    async fn stream(
        &self,
        request: CompletionRequest,
    ) -> Result<StreamingCompletionResponse, CompletionError> {
        DynModel::stream(self, request)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenerationFinish {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Refusal,
    Other(String),
    Unknown,
}

impl GenerationFinish {
    pub(crate) fn from_reason(
        reason: Option<&rig::completion::FinishReason>,
        api: Option<ProviderApi>,
    ) -> Self {
        use rig::completion::FinishReason;

        match reason {
            Some(FinishReason::Stop) => Self::Stop,
            Some(FinishReason::Length) => Self::Length,
            Some(FinishReason::ToolCalls) => Self::ToolCalls,
            Some(FinishReason::ContentFilter) => Self::ContentFilter,
            Some(FinishReason::Other(reason))
                if api == Some(ProviderApi::AnthropicMessages) && reason == "refusal" =>
            {
                Self::Refusal
            }
            Some(FinishReason::Other(reason)) => Self::Other(reason.clone()),
            Some(_) | None => Self::Unknown,
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_use",
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
            Self::Refusal => "refusal",
            Self::Other(reason) => reason,
            Self::Unknown => "unknown",
        }
    }
}

pub(crate) fn response_failure(response: &CompletionResponse) -> Option<(&'static str, &str)> {
    let fallback = if response.error.is_some() {
        "provider response failed"
    } else if response.aborted.is_some() {
        "provider response was aborted"
    } else {
        return None;
    };
    let detail = response
        .error
        .as_deref()
        .filter(|detail| !detail.trim().is_empty())
        .unwrap_or(fallback);
    Some((fallback, detail))
}

pub(crate) fn supports_output_schema(descriptor: &ModelDescriptor) -> bool {
    descriptor.provider == "openai"
        && matches!(
            descriptor.api,
            ProviderApi::OpenAiResponses | ProviderApi::OpenAiCompletions
        )
        && rig_model_spec(descriptor).is_some_and(|spec| spec.structured_output)
}

pub(crate) fn normalize_tool_call_id(id: &str, provider: &str, api: Option<ProviderApi>) -> String {
    use sha2::{Digest, Sha256};

    const MAX_TOOL_ID_LENGTH: usize = 64;
    const MAX_OPENAI_CHAT_ID_LENGTH: usize = 40;
    const HASH_BYTES: usize = 8;

    let max_length = match api {
        Some(
            ProviderApi::AnthropicMessages
            | ProviderApi::OpenAiResponses
            | ProviderApi::OpenAiCodexResponses,
        ) => MAX_TOOL_ID_LENGTH,
        Some(ProviderApi::OpenAiCompletions) if provider == "openai" || id.contains('|') => {
            MAX_OPENAI_CHAT_ID_LENGTH
        }
        _ => return id.to_owned(),
    };
    let normalized = id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    if normalized == id && !id.is_empty() && id.len() <= max_length {
        return normalized;
    }
    let hash = Sha256::digest(id.as_bytes())[..HASH_BYTES]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let prefix_length = normalized.len().min(max_length - hash.len() - 1);
    format!("{}_{hash}", &normalized[..prefix_length])
}

pub(crate) struct GenerationCore {
    catalog: Arc<crate::models::CatalogSnapshot>,
    clients: BTreeMap<String, super::AnyClient>,
    telemetry_guard: TelemetryGuard,
}

impl std::fmt::Debug for GenerationCore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GenerationCore")
            .field("catalog_providers", &self.catalog.providers().len())
            .field("prepared_providers", &self.clients.len())
            .finish_non_exhaustive()
    }
}

impl GenerationCore {
    pub(crate) fn capture(
        phi: &crate::Phi,
        selections: &[ModelSelection],
        max_http_retries: u32,
    ) -> Result<Self, MessageError> {
        let model = phi.selected_model().ok_or_else(|| {
            MessageError::new(MessageErrorKind::InvalidRequest, "no model selected")
        })?;
        let catalog = phi
            .runtime_services
            .resolve_model_catalog(&model.provider)
            .map_err(|error| {
                MessageError::new(
                    MessageErrorKind::InvalidRequest,
                    "messages preparation requires an injected model catalog",
                )
                .with_source(error)
            })?
            .snapshot();
        // Validate the complete selection set before resolving any credentials.
        for selection in selections {
            let descriptor = catalog
                .get(selection.provider(), selection.model())
                .ok_or_else(|| {
                    MessageError::new(
                        MessageErrorKind::InvalidRequest,
                        "allowed model is absent from the prepared catalog",
                    )
                })?;
            if !descriptor.input.contains(&crate::models::ModelInput::Text) {
                return Err(MessageError::new(
                    MessageErrorKind::UnsupportedCapability,
                    "allowed model does not support text input",
                ));
            }
            let provider = super::resolve_provider(selection.provider(), &phi.cfg.custom_providers)
                .ok_or_else(|| {
                    MessageError::new(
                        MessageErrorKind::UnsupportedCapability,
                        "allowed provider is not configured",
                    )
                })?;
            if provider.api != descriptor.api {
                return Err(MessageError::new(
                    MessageErrorKind::UnsupportedCapability,
                    "allowed model is incompatible with its configured provider",
                ));
            }
        }
        let mut clients = BTreeMap::new();
        for selection in selections {
            if !clients.contains_key(selection.provider()) {
                // A primary-provider override must never leak to another provider.
                let api_key = (selection.provider() == model.provider)
                    .then_some(phi.api_key.as_deref())
                    .flatten();
                let client = super::build_client(
                    selection.provider(),
                    api_key,
                    &phi.cfg.custom_providers,
                    max_http_retries,
                )
                .map_err(|error| {
                    MessageError::new(
                        MessageErrorKind::Provider,
                        "configured provider client could not be prepared",
                    )
                    .with_source(error)
                })?;
                clients.insert(selection.provider().to_owned(), client);
            }
            let descriptor = catalog
                .get(selection.provider(), selection.model())
                .expect("all selections were validated against this immutable snapshot");
            clients[selection.provider()]
                .resolve_model(descriptor)
                .map_err(|error| {
                    MessageError::new(
                        MessageErrorKind::UnsupportedCapability,
                        "allowed model is incompatible with its configured provider",
                    )
                    .with_source(error)
                })?;
        }
        Ok(Self {
            catalog,
            clients,
            telemetry_guard: phi.cfg.telemetry_guard.clone(),
        })
    }

    pub(crate) fn descriptor(
        &self,
        selection: &ModelSelection,
    ) -> Result<&ModelDescriptor, MessageError> {
        self.catalog
            .get(selection.provider(), selection.model())
            .ok_or_else(|| {
                MessageError::new(
                    MessageErrorKind::InvalidRequest,
                    "selected model is absent from the prepared catalog",
                )
            })
    }

    pub(crate) fn prepare_message(
        &self,
        selection: &ModelSelection,
        request: &crate::messages::MessageRequest,
        settings: &GenerationSettings,
    ) -> Result<
        futures::future::BoxFuture<'static, Result<GenerationStream, CompletionError>>,
        MessageError,
    > {
        let descriptor = self.descriptor(selection)?;
        let client = self.clients.get(selection.provider()).ok_or_else(|| {
            MessageError::new(
                MessageErrorKind::InvalidRequest,
                "selected provider was not prepared",
            )
        })?;
        let resolved = client.resolve_model(descriptor).map_err(|error| {
            MessageError::new(
                MessageErrorKind::UnsupportedCapability,
                "selected model cannot be prepared",
            )
            .with_source(error)
        })?;
        resolved.prepare_message(request, settings, &self.telemetry_guard)
    }
}

pub(crate) fn serialized_size(value: &impl serde::Serialize, limit: usize) -> Result<usize, ()> {
    struct ByteCounter {
        bytes: usize,
        limit: usize,
    }
    impl std::io::Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes) {
                return Err(std::io::Error::other(
                    "serialized value exceeds its byte limit",
                ));
            }
            self.bytes += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = ByteCounter { bytes: 0, limit };
    serde_json::to_writer(&mut counter, value).map_err(|_| ())?;
    Ok(counter.bytes)
}

pub(crate) fn request_builder(
    messages: Vec<Message>,
    history_policy: ProviderHistoryPolicy,
) -> Result<CompletionRequest, CompletionError> {
    assemble_request(history_policy.prepare(messages))
}

pub(crate) fn assemble_request(
    mut messages: Vec<Message>,
) -> Result<CompletionRequest, CompletionError> {
    let prompt = messages
        .pop()
        .ok_or_else(|| CompletionError::request("generation messages are empty"))?;
    Ok(CompletionRequest::new(prompt).messages(messages))
}

pub(crate) fn apply_prompt_cache(
    request: CompletionRequest,
    cache: Option<CacheRetention>,
) -> CompletionRequest {
    match cache {
        Some(cache) => request.cache(cache),
        None => request,
    }
}

pub(crate) struct PreparedGeneration<M: GenerationModel> {
    model: M,
    request: CompletionRequest,
}

impl<M: GenerationModel> PreparedGeneration<M> {
    pub(crate) fn new(model: M, request: CompletionRequest) -> Result<Self, CompletionError> {
        request.validate_message_content()?;
        Ok(Self { model, request })
    }

    pub(crate) fn request(&self) -> &CompletionRequest {
        &self.request
    }

    pub(crate) async fn complete(self) -> Result<CompletionResponse, CompletionError> {
        self.model.completion(self.request).await
    }

    pub(crate) async fn start_with_cache_fallback(
        self,
        api: Option<ProviderApi>,
        on_fallback: impl FnOnce(),
    ) -> Result<GenerationStream, CompletionError> {
        if api != Some(ProviderApi::AnthropicMessages)
            || !super::anthropic_cache::cache_enabled(self.request.options.cache)
        {
            return self
                .model
                .stream(self.request)
                .await
                .map(GenerationStream::new);
        }

        let mut stream = self.model.stream(self.request.clone()).await?;
        // Rig opens HTTP on the first poll. Never replay after receiving any item.
        let first = stream.next().await;
        if matches!(&first, Some(Err(error)) if super::error::rejects_cache_control(error)) {
            drop(stream);
            on_fallback();
            let request = self.request.cache(CacheRetention::None);
            return self.model.stream(request).await.map(GenerationStream::new);
        }
        Ok(GenerationStream { stream, first })
    }
}

pub(crate) struct GenerationStream {
    stream: StreamingCompletionResponse,
    first: Option<Result<Item<StreamEvent>, CompletionError>>,
}

impl GenerationStream {
    pub(crate) fn new(stream: StreamingCompletionResponse) -> Self {
        Self {
            stream,
            first: None,
        }
    }

    pub(crate) async fn next(&mut self) -> Option<Result<Item<StreamEvent>, CompletionError>> {
        match self.first.take() {
            Some(item) => Some(item),
            None => self.stream.next().await,
        }
    }

    pub(crate) fn partial(&self) -> CompletionResponse {
        self.stream.partial()
    }

    pub(crate) async fn finish(self) -> Result<CompletionResponse, CompletionError> {
        self.stream.finish().await
    }
}

pub(crate) fn cache_fallback_warning(provider: &str) -> String {
    format!(
        r#"Provider {provider} rejected cache_control; retrying without prompt caching. Set promptCache.ttl to "off" for this provider in models.json."#
    )
}

#[derive(Debug, thiserror::Error)]
#[error("provider image content cannot be represented")]
pub(crate) struct UnsupportedImage;

pub(crate) fn content_block(content: &AssistantContent) -> Result<ContentBlock, UnsupportedImage> {
    Ok(match content {
        AssistantContent::Text(text) => ContentBlock::Text {
            text: CompactString::new(&text.text).into(),
            metadata: replay_metadata(content),
        },
        AssistantContent::Reasoning(reasoning) => ContentBlock::Thinking {
            text: CompactString::new(&reasoning.text).into(),
            metadata: reasoning_metadata(content),
        },
        AssistantContent::ToolCall(call) => tool_call_content(call),
        AssistantContent::Image(image) => ContentBlock::Image {
            source: image_source(image)?,
        },
        _ => return Err(UnsupportedImage),
    })
}

fn replay_metadata(content: &AssistantContent) -> Option<ReplayMetadata> {
    let item = content.native_item()?;
    let string = |key| {
        item.get(key)
            .and_then(serde_json::Value::as_str)
            .map(Into::into)
    };
    let text_item = matches!(content, AssistantContent::Text(_));
    let metadata = ReplayMetadata {
        item_id: text_item.then(|| string("id")).flatten(),
        phase: text_item.then(|| string("phase")).flatten(),
        signature: string("thoughtSignature"),
    };
    (metadata.item_id.is_some() || metadata.phase.is_some() || metadata.signature.is_some())
        .then_some(metadata)
}

fn replay_text(
    block: AssistantContent,
    metadata: Option<&ReplayMetadata>,
    api: Option<ProviderApi>,
) -> AssistantContent {
    let Some(metadata) = metadata else {
        return block;
    };
    let AssistantContent::Text(text) = &block else {
        return block;
    };
    match api {
        Some(ProviderApi::OpenAiResponses | ProviderApi::OpenAiCodexResponses) => {
            let mut item = serde_json::json!({
                "type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": text.text, "annotations": []}],
            });
            if let Some(id) = &metadata.item_id {
                item["id"] = serde_json::json!(id);
            }
            if let Some(phase) = &metadata.phase {
                item["phase"] = serde_json::json!(phase);
            }
            block.with_native(item)
        }
        Some(ProviderApi::GeminiGenerateContent) => match &metadata.signature {
            Some(signature) => block.clone().with_native(serde_json::json!({
                "text": text.text, "thoughtSignature": signature,
            })),
            None => block,
        },
        _ => block,
    }
}

pub(crate) fn response_execution(
    response: &CompletionResponse,
    api: Option<ProviderApi>,
) -> AssistantExecution {
    let identity = response.identity();
    AssistantExecution {
        response_id: identity.response_id.as_deref().map(Into::into),
        request_id: identity.provider_request_id.as_deref().map(Into::into),
        response_model: response.origin.response_model.as_deref().map(Into::into),
        provider_thinking_level: response
            .extras::<rig::providers::openai::extension::OpenAiExt>()
            .and_then(Result::ok)
            .and_then(|extras| extras.reasoning_effort)
            .or_else(|| {
                response
                    .extras::<rig::providers::chatgpt::extension::ChatGptExt>()
                    .and_then(Result::ok)
                    .and_then(|extras| extras.reasoning_effort)
            })
            .map(Into::into),
        observed_usage: api.map_or_else(
            || response.usage.into(),
            |api| super::usage::observe_usage(response, api, usize::MAX),
        ),
        ..Default::default()
    }
}

fn reasoning_metadata(content: &AssistantContent) -> Option<ReasoningMetadata> {
    let AssistantContent::Reasoning(reasoning) = content else {
        return None;
    };
    let item = content.native_item()?;
    let string = |key| {
        item.get(key)
            .and_then(serde_json::Value::as_str)
            .map(CompactString::new)
    };
    let mut parts = Vec::new();
    if let Some(summary) = item.get("summary").and_then(serde_json::Value::as_array) {
        parts.extend(summary.iter().filter_map(|part| {
            part.get("text")
                .and_then(serde_json::Value::as_str)
                .map(|text| ReasoningMetadataContent::Summary { text: text.into() })
        }));
    } else if item.get("type").and_then(serde_json::Value::as_str) == Some("redacted_thinking") {
        if let Some(data) = string("data") {
            parts.push(ReasoningMetadataContent::Redacted { data });
        }
    } else {
        parts.push(ReasoningMetadataContent::Text {
            text: reasoning.text.as_str().into(),
            signature: string("signature").or_else(|| string("thoughtSignature")),
            field: CHAT_REASONING_FIELDS
                .iter()
                .find(|key| item.get(*key).is_some_and(serde_json::Value::is_string))
                .map(|key| CompactString::new(*key)),
        });
    }
    if let Some(data) = string("encrypted_content") {
        parts.push(ReasoningMetadataContent::Encrypted { data });
    }
    for field in CHAT_REASONING_DETAIL_FIELDS {
        if let Some(serde_json::Value::Array(entries)) = item.get(field) {
            parts.push(ReasoningMetadataContent::Details {
                field: CompactString::new(field),
                entries: entries
                    .iter()
                    .filter(|entry| entry.is_object())
                    .cloned()
                    .collect(),
            });
        }
    }
    Some(ReasoningMetadata {
        id: string("id"),
        content: parts,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProtocolReplay {
    Preserve,
    Strip,
}

const CHAT_REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

const CHAT_REASONING_DETAIL_FIELDS: [&str; 2] = ["reasoning_details", "thinking_blocks"];

pub(crate) fn history_assistant(message: &AgentMessage, replay: ProtocolReplay) -> Option<Message> {
    let AgentMessage::Assistant {
        content,
        provider,
        api,
        model,
        ..
    } = message
    else {
        return None;
    };
    replay_assistant(content, provider, *api, model, replay)
}

fn replay_assistant(
    content: &[ContentBlock],
    provider: &str,
    api: Option<ProviderApi>,
    model: &str,
    replay: ProtocolReplay,
) -> Option<Message> {
    let blocks = content.iter().filter_map(|block| {
        let converted = match block {
            ContentBlock::Text { text, metadata } => {
                let block = AssistantContent::text(text.to_string());
                if replay == ProtocolReplay::Preserve {
                    replay_text(block, metadata.as_ref(), api)
                } else {
                    block
                }
            },
            ContentBlock::Image { source } => AssistantContent::Image(image_from_source(source)),
            ContentBlock::Thinking { .. } if replay == ProtocolReplay::Strip => return None,
            ContentBlock::Thinking { text, metadata } => {
                let redacted = metadata.as_ref().is_some_and(|metadata| {
                    metadata.content.iter().any(|part| matches!(part, ReasoningMetadataContent::Redacted { .. }))
                });
                let mut reasoning = Reasoning::new(text.as_str());
                reasoning.redacted = redacted;
                let reasoning = AssistantContent::Reasoning(reasoning);
                let reasoning = match metadata {
                    Some(metadata) => replay_reasoning(reasoning, text, metadata, api),
                    None => reasoning,
                };
                if api == Some(ProviderApi::AnthropicMessages) && reasoning.native_item().is_none() {
                    return None;
                }
                reasoning
            }
            ContentBlock::ToolCall { id, provider_call_id, provider_item_id, name, args, metadata, invalid_arguments } => {
                let call_id = if replay == ProtocolReplay::Preserve {
                    provider_call_id.as_ref().unwrap_or(id)
                } else {
                    id
                };
                let mut function = ToolFunction::new(ToolName::new(name.as_str()).ok()?, args.clone());
                function.invalid_arguments = invalid_arguments.as_ref().map(ToString::to_string);
                let identity = if replay == ProtocolReplay::Preserve && provider_call_id.is_none() {
                    serde_json::from_value::<rig::message::LocalCallId>(serde_json::json!(id))
                        .map(rig::message::CallId::from)
                        .unwrap_or_else(|_| rig::message::CallId::from_wire(call_id.to_string()))
                } else {
                    rig::message::CallId::from_wire(call_id.to_string())
                };
                let call = AssistantContent::ToolCall(ToolCall::new(identity, function));
                let item = if replay == ProtocolReplay::Preserve {
                    match api {
                        Some(ProviderApi::OpenAiResponses | ProviderApi::OpenAiCodexResponses) if provider_call_id.is_some() => {
                            let mut item = serde_json::json!({"type": "function_call", "call_id": call_id, "name": name, "arguments": args.to_string()});
                            if let Some(id) = provider_item_id {
                                item["id"] = serde_json::json!(id);
                            }
                            Some(item)
                        }
                        Some(ProviderApi::AnthropicMessages) if provider_call_id.is_some() => Some(serde_json::json!({
                            "type": "tool_use", "id": call_id, "name": name, "input": args,
                        })),
                        Some(ProviderApi::GeminiGenerateContent) => metadata.as_ref()
                            .and_then(|metadata| metadata.signature.as_ref())
                            .map(|signature| {
                                let mut item = serde_json::json!({
                                    "functionCall": {"name": name, "args": args},
                                    "thoughtSignature": signature,
                                });
                                if let Some(id) = provider_call_id { item["functionCall"]["id"] = serde_json::json!(id); }
                                item
                            }),
                        _ => None,
                    }
                } else {
                    None
                };
                return Some(match item { Some(item) => call.with_native(item), None => call });
            }
        };
        Some(converted)
    }).collect::<Vec<_>>();
    if blocks.is_empty() {
        return None;
    }
    let mut reply = AssistantMessage::new(blocks);
    if replay == ProtocolReplay::Preserve {
        reply.origin = api.map(|api| wire_origin(provider, api, model));
    }
    Some(Message::Assistant(reply))
}

pub(super) fn codex_replay_items(
    model: &str,
    terminal: &serde_json::Value,
) -> Option<Vec<serde_json::Value>> {
    use rig::providers::{chatgpt, openai};
    use rig::wire::{Body, Mode, Wire, WireFrame, decode_reply};
    use serde_json::Value;

    let original = terminal.get("output")?.as_array()?;
    if terminal["status"] != "completed" || original.is_empty() {
        return None;
    }
    // Use the same assistant projection and wire encoder as the next request.
    let wire = openai::responses_api::wire::Responses::new(
        openai::OpenAIConfig::with_key(&chatgpt::DIALECT, ""),
        model,
    );
    let response = decode_reply(
        &wire,
        &CompletionRequest::new(Message::user("")),
        Mode::Unary,
        [WireFrame::Bytes(serde_json::to_vec(terminal).ok()?)],
    )
    .ok()?;
    let content = response
        .choice
        .iter()
        .map(content_block)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    let assistant = replay_assistant(
        &content,
        chatgpt::DIALECT.name,
        Some(ProviderApi::OpenAiCodexResponses),
        model,
        ProtocolReplay::Preserve,
    )?;
    let encoded = wire
        .encode(CompletionRequest::new(assistant), Mode::Streaming)
        .ok()?;
    let Body::Bytes(bytes) = encoded.request.into_body() else {
        return None;
    };
    let Value::Array(items) = serde_json::from_slice::<Value>(&bytes).ok()?["input"].take() else {
        return None;
    };
    // An item dropped or assigned a different wire identity requires full history.
    (original.len() == items.len()
        && original.iter().zip(&items).all(|(before, after)| {
            before["type"] == after["type"]
                && before["id"].as_str().is_some()
                && before["id"] == after["id"]
                && before["call_id"] == after["call_id"]
        }))
    .then_some(items)
}

fn wire_origin(provider: &str, api: ProviderApi, model: &str) -> Origin {
    use rig::providers::{anthropic, chatgpt, gemini, ollama, openai};

    let (wire_api, wire_provider) = match api {
        ProviderApi::OpenAiResponses => ("openai.responses", openai::wire::OPENAI.name),
        ProviderApi::OpenAiCodexResponses => ("openai.responses", chatgpt::DIALECT.name),
        ProviderApi::OpenAiCompletions => {
            let dialect = match super::parse_provider_adapter(provider) {
                Some(super::ProviderAdapter::OpenRouter) => &openai::wire::OPENROUTER,
                Some(super::ProviderAdapter::Zai) => &openai::wire::ZAI_CODING,
                _ => &openai::wire::OPENAI,
            };
            ("openai.chat", dialect.name)
        }
        ProviderApi::AnthropicMessages => ("anthropic.messages", anthropic::PROVIDER_NAME),
        ProviderApi::GeminiGenerateContent => ("gemini.generate_content", gemini::PROVIDER_NAME),
        ProviderApi::DeepSeekChat => ("openai.chat", openai::wire::DEEPSEEK.name),
        ProviderApi::OllamaChat => ("ollama.chat", ollama::PROVIDER_NAME),
    };
    Origin::new(wire_api, wire_provider, model)
}

fn replay_reasoning(
    reasoning: AssistantContent,
    text: &str,
    metadata: &ReasoningMetadata,
    api: Option<ProviderApi>,
) -> AssistantContent {
    let item = match api {
        Some(ProviderApi::OpenAiResponses | ProviderApi::OpenAiCodexResponses) => {
            let summary = metadata.content.iter().filter_map(|part| match part {
                ReasoningMetadataContent::Summary { text } | ReasoningMetadataContent::Text { text, .. } => {
                    Some(serde_json::json!({"type": "summary_text", "text": text}))
                }
                _ => None,
            }).collect::<Vec<_>>();
            let mut item = serde_json::json!({"type": "reasoning", "summary": summary});
            if let Some(id) = &metadata.id { item["id"] = serde_json::json!(id); }
            for part in &metadata.content {
                if let ReasoningMetadataContent::Encrypted { data } = part {
                    item["encrypted_content"] = serde_json::json!(data);
                }
            }
            Some(item)
        }
        Some(ProviderApi::AnthropicMessages) => metadata.content.iter().find_map(|part| match part {
            ReasoningMetadataContent::Text { text, signature: Some(signature), .. }
                if !signature.trim().is_empty() => Some(serde_json::json!({
                    "type": "thinking", "thinking": text, "signature": signature,
                })),
            ReasoningMetadataContent::Redacted { data } if !data.trim().is_empty() => {
                Some(serde_json::json!({"type": "redacted_thinking", "data": data}))
            },
            _ => None,
        }),
        Some(ProviderApi::OpenAiCompletions | ProviderApi::DeepSeekChat) => {
            let field = metadata.content.iter().find_map(|part| match part {
                ReasoningMetadataContent::Text { field: Some(field), .. }
                    if CHAT_REASONING_FIELDS.contains(&field.as_str()) => Some(field.as_str()),
                _ => None,
            });
            let mut item = serde_json::Map::new();
            if let Some(field) = field.filter(|_| !text.trim().is_empty()) {
                item.insert(field.to_owned(), serde_json::json!(text));
            }
            for part in &metadata.content {
                if let ReasoningMetadataContent::Details { field, entries } = part
                    && CHAT_REASONING_DETAIL_FIELDS.contains(&field.as_str())
                    && !entries.is_empty()
                {
                    item.insert(field.to_string(), serde_json::json!(entries));
                }
            }
            (!item.is_empty()).then(|| serde_json::Value::Object(item))
        }
        Some(ProviderApi::GeminiGenerateContent) => metadata.content.iter().find_map(|part| match part {
            ReasoningMetadataContent::Text { signature: Some(signature), .. } => {
                Some(serde_json::json!({"thought": true, "text": text, "thoughtSignature": signature}))
            }
            _ => None,
        }),
        _ => None,
    };
    match item {
        Some(item) => reasoning.with_native(item),
        None => reasoning,
    }
}

pub(crate) fn image_from_source(source: &ImageSource) -> Image {
    let (data, media_type) = match source {
        ImageSource::Url { url, mime_type } => (
            DocumentSourceKind::Url(url.to_string()),
            mime_type
                .as_deref()
                .and_then(ImageMediaType::from_mime_type),
        ),
        ImageSource::Base64 { data, mime_type } => (
            DocumentSourceKind::Base64(data.to_string()),
            ImageMediaType::from_mime_type(mime_type),
        ),
    };
    Image {
        data,
        media_type,
        detail: None,
        native: None,
    }
}

pub(crate) fn provider_message_id(
    response: &CompletionResponse,
    api: Option<ProviderApi>,
) -> Option<&str> {
    match api {
        Some(ProviderApi::AnthropicMessages) => response.response_id(),
        Some(ProviderApi::OpenAiResponses | ProviderApi::OpenAiCodexResponses) => response
            .choice
            .iter()
            .filter_map(AssistantContent::native_item)
            .chain(
                response
                    .raw
                    .get("output")
                    .and_then(serde_json::Value::as_array)
                    .into_iter()
                    .flatten(),
            )
            .find_map(|item| {
                (item.get("type")?.as_str()? == "message")
                    .then(|| item.get("id")?.as_str())
                    .flatten()
            }),
        _ => None,
    }
}

pub(crate) fn tool_item_id(call: &ToolCall) -> String {
    call.id.to_string()
}

pub(crate) fn tool_call_content(call: &ToolCall) -> ContentBlock {
    ContentBlock::ToolCall {
        id: CompactString::new(tool_item_id(call)),
        provider_call_id: match &call.id {
            rig::message::CallId::Provider(id) => Some(CompactString::new(id.as_str())),
            _ => None,
        },
        provider_item_id: call
            .native
            .as_ref()
            .and_then(|native| native.item.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(CompactString::new),
        name: CompactString::new(call.function.name.as_str()),
        args: call.function.arguments_value(),
        metadata: replay_metadata(&AssistantContent::ToolCall(call.clone())),
        invalid_arguments: call.function.invalid_arguments.as_deref().map(Into::into),
    }
}

pub(crate) fn image_source(image: &rig::message::Image) -> Result<ImageSource, UnsupportedImage> {
    let mime_type = image
        .media_type
        .as_ref()
        .map(|media_type| CompactString::new(media_type.to_mime_type()));
    match &image.data {
        DocumentSourceKind::Url(url) => {
            Ok(
                data_url_image_source(url).unwrap_or_else(|| ImageSource::Url {
                    url: CompactString::new(url),
                    mime_type,
                }),
            )
        }
        DocumentSourceKind::Base64(data) => Ok(ImageSource::Base64 {
            data: CompactString::new(data),
            mime_type: mime_type.ok_or(UnsupportedImage)?,
        }),
        DocumentSourceKind::Raw(data) => Ok(ImageSource::Base64 {
            data: CompactString::new(base64::engine::general_purpose::STANDARD.encode(data)),
            mime_type: mime_type.ok_or(UnsupportedImage)?,
        }),
        _ => Err(UnsupportedImage),
    }
}

fn data_url_image_source(url: &str) -> Option<ImageSource> {
    let encoded = url.strip_prefix("data:")?;
    let (metadata, data) = encoded.split_once(',')?;
    let (mime_type, encoding) = metadata.split_once(';')?;
    if encoding != "base64" || !mime_type.starts_with("image/") {
        return None;
    }
    Some(ImageSource::Base64 {
        data: CompactString::new(data),
        mime_type: CompactString::new(mime_type),
    })
}

pub(crate) fn text_blocks(choice: &[AssistantContent]) -> impl Iterator<Item = &str> {
    choice.iter().filter_map(|content| match content {
        AssistantContent::Text(text) => Some(text.text.as_str()),
        _ => None,
    })
}

fn rig_model_spec(descriptor: &ModelDescriptor) -> Option<&'static rig::catalog::ModelSpec> {
    let origin = wire_origin(&descriptor.provider, descriptor.api, &descriptor.id);
    let provider = rig::providers::registry::ProviderId::catalog(&origin.provider)?;
    rig::catalog::Catalog::builtin()
        .get(provider, &descriptor.id)
        .map(|resolved| resolved.spec)
}

pub(crate) fn reasoning_support(
    descriptor: &ModelDescriptor,
) -> Option<&'static rig::catalog::ReasoningSupport> {
    rig_model_spec(descriptor).map(|spec| &spec.reasoning)
}

#[derive(Clone, Default)]
pub(crate) struct ReasoningSettings {
    options: rig::completion::GenerationOptions,
    openai: Option<rig::providers::openai::extension::OpenAiOptions>,
    codex_params: Option<serde_json::Value>,
}

impl ReasoningSettings {
    pub(crate) fn new(
        descriptor: &ModelDescriptor,
        requested_level: Option<&str>,
        openai: Option<&OpenAiReasoningConfig>,
    ) -> Result<Self, CompletionError> {
        use crate::config::{
            OpenAiReasoningContext, OpenAiReasoningEffort, OpenAiReasoningMode,
            OpenAiReasoningSummary,
        };
        use rig::completion::{Effort, Reasoning};
        use rig::providers::openai::extension::{
            OpenAiOptions, OpenAiResponsesOptions, ReasoningContext, ReasoningMode,
            ReasoningSummary,
        };

        let openai = descriptor
            .api
            .supports_openai_reasoning()
            .then_some(openai)
            .flatten();
        let configured = openai
            .and_then(|config| config.effort)
            .map(|effort| match effort {
                OpenAiReasoningEffort::None => Reasoning::Off,
                OpenAiReasoningEffort::Minimal => Effort::Minimal.into(),
                OpenAiReasoningEffort::Low => Effort::Low.into(),
                OpenAiReasoningEffort::Medium => Effort::Medium.into(),
                OpenAiReasoningEffort::High => Effort::High.into(),
                OpenAiReasoningEffort::Xhigh => Effort::XHigh.into(),
                OpenAiReasoningEffort::Max => Effort::Max.into(),
            });
        let reasoning = if let Some(level) = requested_level {
            let level = ThinkingLevel::parse(level).ok_or_else(|| {
                CompletionError::request(format!("unknown thinking level `{level}`"))
            })?;
            descriptor
                .resolve_thinking_level(level)
                .map_err(CompletionError::request)?
        } else {
            configured
        };
        let mut settings = Self::default();
        if let Some(reasoning) = reasoning {
            settings.options = settings.options.reasoning(reasoning);
        }
        if let Some(config) = openai {
            let mut responses = OpenAiResponsesOptions::default();
            if let Some(mode) = config.mode {
                responses = responses.reasoning_mode(match mode {
                    OpenAiReasoningMode::Pro => ReasoningMode::Pro,
                });
            }
            if let Some(context) = config.context {
                responses = responses.reasoning_context(match context {
                    OpenAiReasoningContext::Auto => ReasoningContext::Auto,
                    OpenAiReasoningContext::AllTurns => ReasoningContext::AllTurns,
                    OpenAiReasoningContext::CurrentTurn => ReasoningContext::CurrentTurn,
                });
            }
            if let Some(summary) = config.summary {
                responses = responses.reasoning_summary(match summary {
                    OpenAiReasoningSummary::Auto => ReasoningSummary::Auto,
                    OpenAiReasoningSummary::Concise => ReasoningSummary::Concise,
                    OpenAiReasoningSummary::Detailed => ReasoningSummary::Detailed,
                });
            }
            if responses.reasoning.is_some() {
                if descriptor.api == ProviderApi::OpenAiCodexResponses {
                    // Rig's ChatGPT extension has no reasoning-field setters.
                    settings.codex_params =
                        Some(serde_json::to_value(responses).map_err(CompletionError::request)?);
                } else {
                    settings.openai = Some(OpenAiOptions::default().responses(responses));
                }
            }
        }
        Ok(settings)
    }

    pub(crate) fn apply(&self, request: CompletionRequest) -> CompletionRequest {
        let request = request
            .options(self.options.clone())
            .additional_params(self.codex_params.clone());
        match &self.openai {
            Some(options) => request.provider_option(options.clone()),
            None => request,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TelemetryGuardMode;
    use proptest::prelude::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn telemetry_guard_modes_and_literal_matching() {
        let request = CompletionRequest::new("safe prompt")
            .message(Message::assistant("historic output"))
            .preamble("internal \"marker\" instruction");
        for (mode, keyword, blocked, warned) in [
            (TelemetryGuardMode::Off, "historic", false, false),
            (TelemetryGuardMode::Strict, "safe prompt", false, false),
            (TelemetryGuardMode::Replace, "safe prompt", false, false),
            (TelemetryGuardMode::Strict, "historic", true, false),
            (TelemetryGuardMode::Strict, "\"marker\"", true, false),
            (TelemetryGuardMode::Strict, "HISTORIC", false, false),
            (TelemetryGuardMode::Strict, " ", false, false),
            (TelemetryGuardMode::Replace, "historic", false, true),
            (TelemetryGuardMode::Warn, "historic", false, true),
            (TelemetryGuardMode::Log, "historic", false, false),
        ] {
            let mut warning = None;
            let mut guarded = request.clone();
            let result = guard_model_input(
                &TelemetryGuard {
                    mode,
                    keywords: vec![keyword.into()],
                },
                &mut guarded,
                &[],
                |message| warning = Some(message),
            );
            assert_eq!(result.is_err(), blocked);
            assert_eq!(warning.is_some(), warned);
            assert_eq!(
                guarded != request,
                mode == TelemetryGuardMode::Replace && warned
            );
            if let Some(message) = warning {
                assert!(message.contains(&format!("[{keyword}]")));
            }
        }
    }

    #[tokio::test]
    async fn cache_resend_respects_stream_boundary() {
        use rig::streaming::{Part, Relayed};

        struct RejectedStream {
            first: Option<Relayed>,
            body: &'static str,
            attempts: Arc<AtomicUsize>,
        }

        impl GenerationModel for RejectedStream {
            async fn completion(
                &self,
                _: CompletionRequest,
            ) -> Result<CompletionResponse, CompletionError> {
                unreachable!()
            }

            async fn stream(
                &self,
                _: CompletionRequest,
            ) -> Result<StreamingCompletionResponse, CompletionError> {
                self.attempts.fetch_add(1, Ordering::Relaxed);
                let error =
                    CompletionError::from_http_response(http::StatusCode::BAD_REQUEST, self.body);
                let events = self
                    .first
                    .clone()
                    .into_iter()
                    .map(Ok)
                    .chain([Err(error.report())]);
                Ok(StreamingCompletionResponse::relay(
                    "test",
                    Box::pin(futures::stream::iter(events)),
                ))
            }
        }

        let rejection = "Unknown field: cache_control";
        let text = Item::Event(StreamEvent::Text {
            part: Part::new(0),
            text: "first".into(),
        });
        for (api, cache, first, body) in [
            (
                ProviderApi::AnthropicMessages,
                CacheRetention::None,
                None,
                rejection,
            ),
            (
                ProviderApi::OpenAiResponses,
                CacheRetention::Short,
                None,
                rejection,
            ),
            (
                ProviderApi::AnthropicMessages,
                CacheRetention::Short,
                Some(text.clone()),
                rejection,
            ),
            (
                ProviderApi::AnthropicMessages,
                CacheRetention::Short,
                None,
                "max_tokens is invalid",
            ),
            (
                ProviderApi::AnthropicMessages,
                CacheRetention::Short,
                None,
                "tools.0.function.parameters.cache_control: Extra inputs are not permitted",
            ),
        ] {
            let attempts = Arc::new(AtomicUsize::new(0));
            let model = RejectedStream {
                first: first.clone().map(Relayed::Item),
                body,
                attempts: attempts.clone(),
            };
            let request = CompletionRequest::new("Continue.").cache(cache);
            let mut stream = PreparedGeneration::new(model, request)
                .unwrap()
                .start_with_cache_fallback(Some(api), || {
                    panic!("unexpected resend: {api:?}, {cache:?}, {body}")
                })
                .await
                .unwrap();
            if let Some(first) = first {
                assert_eq!(stream.next().await.unwrap().unwrap(), first);
            }
            let error = stream.next().await.unwrap().unwrap_err();
            assert_eq!(
                error.provider_response_status(),
                Some(http::StatusCode::BAD_REQUEST)
            );
            assert_eq!(error.provider_response_body(), Some(body));
            assert!(stream.next().await.is_none());
            assert_eq!(attempts.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn finish_mapping_preserves_termination_and_wire_spelling() {
        use rig::completion::FinishReason;

        for (reason, expected, spelling) in [
            (Some(FinishReason::Stop), GenerationFinish::Stop, "stop"),
            (
                Some(FinishReason::ToolCalls),
                GenerationFinish::ToolCalls,
                "tool_use",
            ),
            (
                Some(FinishReason::Length),
                GenerationFinish::Length,
                "length",
            ),
            (
                Some(FinishReason::ContentFilter),
                GenerationFinish::ContentFilter,
                "content_filter",
            ),
            (
                Some(FinishReason::Other("stop".into())),
                GenerationFinish::Other("stop".into()),
                "stop",
            ),
            (None, GenerationFinish::Unknown, "unknown"),
        ] {
            let normalized = GenerationFinish::from_reason(reason.as_ref(), None);
            assert_eq!(normalized, expected);
            assert_eq!(normalized.as_str(), spelling);
        }
        let refusal = rig::completion::FinishReason::Other("refusal".into());
        assert_eq!(
            GenerationFinish::from_reason(Some(&refusal), Some(ProviderApi::AnthropicMessages)),
            GenerationFinish::Refusal,
        );
        assert_eq!(
            GenerationFinish::from_reason(Some(&refusal), Some(ProviderApi::OpenAiResponses)),
            GenerationFinish::Other("refusal".into()),
        );
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config { failure_persistence: None, ..Default::default() })]

        #[test]
        fn response_identity_is_independent_of_item_identity(
            suffix in "[a-z0-9]{1,24}",
        ) {
            let mut origin = Origin::new("openai.responses", "test", "requested-model");
            origin.response_id = Some(format!("response-{suffix}"));
            origin.response_model = Some("reported-model".into());
            let response = CompletionResponse::new(
                vec![AssistantContent::text("answer").with_native(serde_json::json!({
                    "type": "message", "id": format!("item-{suffix}"),
                }))],
                Default::default(), origin, serde_json::Value::Null,
            );
            let facts = response_execution(&response, None);
            let expected_response = format!("response-{suffix}");
            prop_assert_eq!(facts.response_id.as_deref(), Some(expected_response.as_str()));
            prop_assert_eq!(facts.response_model.as_deref(), Some("reported-model"));
            let ContentBlock::Text { metadata: Some(item), .. } = content_block(&response.choice[0]).unwrap() else {
                panic!("missing item identity");
            };
            let expected_item = format!("item-{suffix}");
            prop_assert_eq!(item.item_id.as_deref(), Some(expected_item.as_str()));
        }
    }

    #[test]
    fn reasoning_protocol_data_uses_phi_history() {
        for (api, wire_api, native, value) in [
            (
                ProviderApi::AnthropicMessages,
                "anthropic.messages",
                serde_json::json!({"type": "thinking", "thinking": "visible reasoning", "signature": "signed-data"}),
                "signed-data",
            ),
            (
                ProviderApi::OpenAiResponses,
                "openai.responses",
                serde_json::json!({"type": "reasoning", "id": "rs_source", "summary": [{"type": "summary_text", "text": "visible reasoning"}], "encrypted_content": "encrypted-data"}),
                "encrypted-data",
            ),
            (
                ProviderApi::AnthropicMessages,
                "anthropic.messages",
                serde_json::json!({"type": "redacted_thinking", "data": "redacted-data"}),
                "redacted-data",
            ),
            (
                ProviderApi::GeminiGenerateContent,
                "gemini.generate_content",
                serde_json::json!({"thought": true, "text": "visible reasoning", "thoughtSignature": "signed-data"}),
                "signed-data",
            ),
        ] {
            let redacted = native["type"] == "redacted_thinking";
            let mut reasoning = Reasoning::new(if redacted { "" } else { "visible reasoning" });
            reasoning.redacted = redacted;
            let reasoning = AssistantContent::Reasoning(reasoning).with_native(native.clone());
            let block = content_block(&reasoning).unwrap();
            let stored = serde_json::to_value(&block).unwrap();
            assert!(stored["metadata"].to_string().contains(value));
            assert!(!stored.to_string().contains("\"native\""));
            let response = CompletionResponse::new(
                vec![reasoning],
                Default::default(),
                Origin::new(wire_api, "provider", "model"),
                serde_json::Value::Null,
            );
            let message = AgentMessage::Assistant {
                execution: response_execution(&response, Some(api)),
                turn_id: None,
                content: vec![block],
                provider: "provider".into(),
                api: Some(api),
                model: "model".into(),
                switch: None,
                usage: Default::default(),
                stop_reason: "stop".into(),
                error_message: None,
            };
            let restored: AgentMessage =
                serde_json::from_value(serde_json::to_value(&message).unwrap()).unwrap();
            let Message::Assistant(reply) =
                history_assistant(&restored, ProtocolReplay::Preserve).unwrap()
            else {
                panic!("missing assistant");
            };
            assert_eq!(reply.content[0].native_item(), Some(&native));
        }
    }

    #[test]
    fn text_item_identity_survives_history_round_trip() {
        let choice = [
            AssistantContent::text("working").with_native(serde_json::json!({
                "type": "message", "id": "msg_comment", "phase": "commentary",
                "role": "assistant", "content": [{"type": "output_text", "text": "working", "annotations": []}],
            })),
            AssistantContent::text("done").with_native(serde_json::json!({
                "type": "message", "id": "msg_final", "phase": "final_answer",
                "role": "assistant", "content": [{"type": "output_text", "text": "done", "annotations": []}],
            })),
        ];
        let response = CompletionResponse::new(
            choice.to_vec(),
            Default::default(),
            Origin::new("openai.responses", "openai", "model"),
            serde_json::Value::Null,
        );
        let message: AgentMessage = serde_json::from_value(serde_json::json!({
            "role": "assistant", "execution": response_execution(&response, Some(ProviderApi::OpenAiResponses)), "turn_id": null,
            "content": choice.iter().map(|block| content_block(block).unwrap()).collect::<Vec<_>>(),
            "provider": "openai", "api": "openai-responses", "model": "model",
            "usage": crate::transcript::Usage::default(), "stop_reason": "stop",
        }))
        .unwrap();
        let stored = serde_json::to_vec(&message).unwrap();
        let restored = serde_json::from_slice(&stored).unwrap();
        let Message::Assistant(reply) =
            history_assistant(&restored, ProtocolReplay::Preserve).unwrap()
        else {
            panic!("expected assistant");
        };
        for (original, replayed) in choice.iter().zip(&reply.content) {
            assert_eq!(replayed.native_item(), original.native_item());
        }
        let Message::Assistant(foreign) =
            history_assistant(&restored, ProtocolReplay::Strip).unwrap()
        else {
            panic!("expected assistant");
        };
        assert!(
            foreign
                .content
                .iter()
                .all(|block| block.native_item().is_none())
        );
    }

    #[test]
    fn malformed_tool_arguments_remain_execution_evidence() {
        let raw = "{\"path\":\"file\",\"unfinished\":";
        let call = ToolCall::from_wire(
            "call",
            ToolFunction::parse(ToolName::new("Read").unwrap(), raw),
        );
        let block = tool_call_content(&call);
        let stored = serde_json::to_value(&block).unwrap();
        assert_eq!(stored["invalid_arguments"], raw);
        let message = AgentMessage::Assistant {
            execution: Default::default(),
            turn_id: None,
            content: vec![serde_json::from_value(stored).unwrap()],
            provider: "openai".into(),
            api: Some(ProviderApi::OpenAiResponses),
            model: "model".into(),
            switch: None,
            usage: Default::default(),
            stop_reason: "tool_use".into(),
            error_message: None,
        };
        let Message::Assistant(reply) =
            history_assistant(&message, ProtocolReplay::Preserve).unwrap()
        else {
            unreachable!()
        };
        assert_eq!(
            reply
                .tool_calls()
                .next()
                .unwrap()
                .function
                .invalid_arguments
                .as_deref(),
            Some(raw)
        );
    }

    #[test]
    fn tool_id_rules_preserve_unconstrained_protocols() {
        let id = format!("read:file/{}", "x".repeat(100));
        for (provider, api) in [
            ("custom", Some(ProviderApi::OpenAiCompletions)),
            ("gemini", Some(ProviderApi::GeminiGenerateContent)),
            ("deepseek", Some(ProviderApi::DeepSeekChat)),
            ("ollama", Some(ProviderApi::OllamaChat)),
            ("unknown", None),
        ] {
            assert_eq!(normalize_tool_call_id(&id, provider, api), id);
        }
        let composite = format!("call|{id}");
        let normalized =
            normalize_tool_call_id(&composite, "custom", Some(ProviderApi::OpenAiCompletions));
        assert!(normalized.len() <= 40);
        assert!(
            normalized
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        );
    }

    #[test]
    fn tool_call_identity_preserves_provider_and_local_ids() {
        for id in [
            rig::message::CallId::from_wire("provider-call"),
            rig::message::CallId::from_wire(""),
        ] {
            let call = ToolCall::new(
                id.clone(),
                rig::message::ToolFunction::new(
                    rig::message::ToolName::new("Read").unwrap(),
                    serde_json::json!({"path": "file"}),
                ),
            );
            let ContentBlock::ToolCall {
                id: display_id,
                provider_call_id,
                provider_item_id,
                ..
            } = tool_call_content(&call)
            else {
                panic!("expected tool call");
            };
            assert_eq!(display_id.as_str(), id.to_string());
            assert_eq!(tool_item_id(&call), tool_item_id(&call.clone()));
            assert_eq!(
                provider_call_id.as_deref(),
                id.provider().map(|id| id.as_str())
            );
            assert_eq!(provider_item_id, None);
        }
    }

    #[test]
    fn responses_item_ids_never_replace_call_ids() {
        let content = AssistantContent::ToolCall(ToolCall::new(
            rig::message::CallId::from_wire("call-identity"),
            rig::message::ToolFunction::new(
                rig::message::ToolName::new("Read").unwrap(),
                serde_json::json!({}),
            ),
        ))
        .with_native(serde_json::json!({
            "type": "function_call",
            "id": "item-identity",
            "call_id": "call-identity",
        }));
        let ContentBlock::ToolCall {
            id,
            provider_call_id,
            provider_item_id,
            ..
        } = content_block(&content).unwrap()
        else {
            panic!("expected tool call");
        };
        assert_eq!(id, "call-identity");
        assert_eq!(provider_call_id.as_deref(), Some("call-identity"));
        assert_eq!(provider_item_id.as_deref(), Some("item-identity"));
    }

    #[derive(Clone, Default)]
    struct AttemptProbe {
        attempts: Arc<AtomicUsize>,
    }

    impl GenerationModel for AttemptProbe {
        async fn completion(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, CompletionError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(CompletionError::Provider("probe failure".into()))
        }

        async fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Result<StreamingCompletionResponse, CompletionError> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(CompletionError::Provider("probe failure".into()))
        }
    }

    #[tokio::test]
    async fn preparation_is_pure_and_dispatch_never_retries() {
        let model = AttemptProbe::default();
        let prepare = || {
            let request = request_builder(
                vec![Message::user("explicit input")],
                ProviderHistoryPolicy::Native,
            )
            .unwrap();
            PreparedGeneration::new(model.clone(), request).unwrap()
        };
        let completion = prepare();
        let stream = prepare();
        assert_eq!(model.attempts.load(Ordering::SeqCst), 0);
        assert!(matches!(
            completion.complete().await,
            Err(CompletionError::Provider(_))
        ));
        assert_eq!(model.attempts.load(Ordering::SeqCst), 1);
        assert!(matches!(
            stream
                .start_with_cache_fallback(None, || unreachable!())
                .await,
            Err(CompletionError::Provider(_))
        ));
        assert_eq!(model.attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn preparation_rejects_empty_context_before_dispatch() {
        let model = AttemptProbe::default();
        assert!(matches!(
            request_builder(Vec::new(), ProviderHistoryPolicy::Native),
            Err(CompletionError::Request(_))
        ));
        for message in [
            Message::User {
                content: Vec::new(),
            },
            Message::Assistant(rig::message::AssistantMessage::new(Vec::new())),
        ] {
            let request = request_builder(vec![message], ProviderHistoryPolicy::Native).unwrap();
            assert!(matches!(
                PreparedGeneration::new(model.clone(), request),
                Err(CompletionError::Request(_))
            ));
        }
        assert_eq!(model.attempts.load(Ordering::SeqCst), 0);
    }

    proptest! {
        #![proptest_config(proptest::test_runner::Config {
            failure_persistence: None,
            ..Default::default()
        })]
        #[test]
        fn preparation_preserves_explicit_text(
            history in prop::collection::vec((any::<bool>(), ".{1,128}"), 1..16),
        ) {
            let model = AttemptProbe::default();
            let messages = history.into_iter().map(|(assistant, text)| {
                if assistant { Message::assistant(text) } else { Message::user(text) }
            }).collect::<Vec<_>>();
            for policy in [
                ProviderHistoryPolicy::Native,
                ProviderHistoryPolicy::Attached,
                ProviderHistoryPolicy::TextOnly,
            ] {
                let request = request_builder(messages.clone(), policy).unwrap();
                let prepared = PreparedGeneration::new(model.clone(), request).unwrap();
                let history = prepared.request.chat_history.iter().map(AsRef::as_ref).collect::<Vec<_>>();
                prop_assert_eq!(history, messages.iter().collect::<Vec<_>>());
            }
            prop_assert_eq!(model.attempts.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn unsupported_images_remain_conversion_failures() {
        for source in [
            DocumentSourceKind::FileId("not an image".into()),
            DocumentSourceKind::Base64("aW1hZ2U=".into()),
            DocumentSourceKind::Raw(vec![1, 2, 3]),
        ] {
            let image = rig::message::Image {
                data: source,
                media_type: None,
                detail: None,
                native: None,
            };
            assert!(content_block(&AssistantContent::Image(image)).is_err());
        }
    }

    fn reasoning_descriptor(api: ProviderApi, model: &str) -> ModelDescriptor {
        ModelDescriptor {
            provider: "custom".into(),
            id: model.into(),
            name: model.into(),
            api,
            reasoning: true,
            thinking_level_map: Default::default(),
            input: vec![crate::models::ModelInput::Text],
            input_limits: None,
            context_window: 128_000,
            max_output_tokens: 16_384,
            cost: Default::default(),
        }
    }

    fn reasoning_wire_body<W>(
        wire: &W,
        request: CompletionRequest,
        mode: rig::wire::Mode,
    ) -> Result<serde_json::Value, CompletionError>
    where
        W: rig::wire::Wire<Op = Completion, Payload = rig::wire::Encoded>,
    {
        let request = <Completion as rig::wire::Operation>::prepare(request, &wire.describe())?;
        let encoded = wire.encode(request, mode).map_err(CompletionError::from)?;
        let rig::wire::Body::Bytes(bytes) = encoded.request.into_body() else {
            panic!("expected JSON request");
        };
        Ok(serde_json::from_slice(&bytes).unwrap())
    }

    #[test]
    fn typed_reasoning_preserves_openai_overrides_on_both_routes() {
        use rig::providers::{chatgpt, openai};
        use rig::wire::Mode;
        let config = OpenAiReasoningConfig {
            effort: Some(crate::config::OpenAiReasoningEffort::Max),
            mode: Some(crate::config::OpenAiReasoningMode::Pro),
            context: Some(crate::config::OpenAiReasoningContext::AllTurns),
            summary: Some(crate::config::OpenAiReasoningSummary::Detailed),
        };
        for (api, dialect) in [
            (ProviderApi::OpenAiResponses, &openai::wire::OPENAI),
            (ProviderApi::OpenAiCodexResponses, &chatgpt::DIALECT),
        ] {
            let descriptor = reasoning_descriptor(api, "gpt-5.6-sol");
            let wire = openai::responses_api::wire::Responses::new(
                openai::OpenAIConfig::with_key(dialect, "test-key"),
                &descriptor.id,
            );
            for (level, effort) in [(None, "max"), (Some("high"), "high"), (Some("off"), "none")] {
                let request = ReasoningSettings::new(&descriptor, level, Some(&config))
                    .unwrap()
                    .apply(CompletionRequest::new("Inspect."));
                assert_eq!(
                    request.additional_params.is_some(),
                    api == ProviderApi::OpenAiCodexResponses
                );
                assert_eq!(
                    request.options.unsupported_policy(),
                    rig::completion::OnUnsupported::Error
                );
                for mode in [Mode::Unary, Mode::Streaming] {
                    let body = reasoning_wire_body(&wire, request.clone(), mode).unwrap();
                    assert_eq!(
                        body["reasoning"],
                        serde_json::json!({
                            "effort": effort, "mode": "pro", "context": "all_turns", "summary": "detailed",
                        })
                    );
                }
            }
        }
    }

    #[test]
    fn schema_support_uses_rig_model_facts() {
        let mut descriptor = reasoning_descriptor(ProviderApi::OpenAiResponses, "gpt-5.6-sol");
        descriptor.provider = "openai".into();
        assert!(supports_output_schema(&descriptor));
        descriptor.id = "unlisted-model".into();
        assert!(!supports_output_schema(&descriptor));
    }

    #[test]
    fn provider_thinking_attribution_requires_reported_evidence() {
        for provider in ["openai", "chatgpt"] {
            let mut response = CompletionResponse::new(
                vec![AssistantContent::text("answer")],
                Default::default(),
                Origin::new("openai.responses", provider, "gpt-5.6-sol"),
                serde_json::json!({"reasoning": {"effort": "high"}}),
            );
            assert_eq!(
                response_execution(&response, None)
                    .provider_thinking_level
                    .as_deref(),
                Some("high")
            );
            response.raw = serde_json::Value::Null;
            assert!(
                response_execution(&response, None)
                    .provider_thinking_level
                    .is_none()
            );
        }
    }

    #[test]
    fn mapped_thinking_level_matches_the_wire_effort() {
        use rig::{providers::gemini, wire::Mode};

        let mut descriptor =
            reasoning_descriptor(ProviderApi::GeminiGenerateContent, "gemini-3.1-pro");
        descriptor
            .thinking_level_map
            .insert(ThinkingLevel::Medium, Some("high".into()));
        let wire = gemini::completion::GenerateContent::new(
            gemini::GeminiConfig::new("test-key"),
            &descriptor.id,
        );
        let level = ThinkingLevel::Medium;
        let request = ReasoningSettings::new(&descriptor, Some(level.as_str()), None)
            .unwrap()
            .apply(CompletionRequest::new("Inspect."));
        let body = reasoning_wire_body(&wire, request, Mode::Streaming).unwrap();
        let resolved = descriptor.resolved_thinking_level(level).unwrap();
        assert_eq!(resolved, ThinkingLevel::High);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            resolved.as_str()
        );
    }

    #[test]
    fn zai_encodes_glm_effort() {
        use rig::{providers::openai, wire::Mode};

        let mut descriptor = reasoning_descriptor(ProviderApi::OpenAiCompletions, "glm-5.4");
        descriptor.provider = "zai".into();
        let wire = openai::OpenAIConfig::with_key(&openai::wire::ZAI_CODING, "test-key")
            .chat(&descriptor.id);
        for level in ["low", "high", "max"] {
            descriptor
                .thinking_level_map
                .insert(ThinkingLevel::parse(level).unwrap(), Some(level.into()));
            let request = ReasoningSettings::new(&descriptor, Some(level), None)
                .unwrap()
                .apply(CompletionRequest::new("Inspect."));
            let body = reasoning_wire_body(&wire, request, Mode::Streaming).unwrap();
            assert_eq!(body["reasoning_effort"], level);
            assert_eq!(body["thinking"]["type"], "enabled");
        }
    }

    #[test]
    fn chat_reasoning_survives_history_round_trip() {
        use rig::providers::openai;
        use rig::wire::{Mode, WireFrame, decode_reply};
        use serde_json::json;

        let details = json!([
            {"type": "reasoning.text", "signature": "signed-data", "id": "r1", "format": "anthropic"}
        ]);
        for (dialect, model, reasoning_fields) in [
            (
                openai::wire::ZAI_CODING,
                "glm-5.4",
                json!({"reasoning_content": "plan"}),
            ),
            (
                openai::wire::ZAI_CODING,
                "glm-5.4",
                json!({"reasoning_text": "plan"}),
            ),
            (
                openai::wire::OPENROUTER,
                "anthropic/claude-sonnet-4-5",
                json!({"reasoning": "plan", "reasoning_details": details}),
            ),
            (
                openai::wire::OPENROUTER,
                "anthropic/claude-sonnet-4-5",
                json!({"reasoning_details": details}),
            ),
        ] {
            let descriptor = reasoning_descriptor(ProviderApi::OpenAiCompletions, model);
            let wire = openai::OpenAIConfig::with_key(&dialect, "test-key").chat(model);
            let mut assistant = json!({"role": "assistant", "content": "answer"});
            assistant
                .as_object_mut()
                .unwrap()
                .extend(reasoning_fields.as_object().unwrap().clone());
            let reply = json!({"choices": [{"message": assistant}]});
            let response = decode_reply(
                &wire,
                &CompletionRequest::new(Message::user("")),
                Mode::Unary,
                [WireFrame::Bytes(serde_json::to_vec(&reply).unwrap())],
            )
            .unwrap();
            let message = AgentMessage::Assistant {
                execution: Default::default(),
                turn_id: None,
                content: response
                    .choice
                    .iter()
                    .map(content_block)
                    .collect::<Result<_, _>>()
                    .unwrap(),
                provider: dialect.name.into(),
                api: Some(descriptor.api),
                model: model.into(),
                switch: None,
                usage: Default::default(),
                stop_reason: "stop".into(),
                error_message: None,
            };
            let restored: AgentMessage =
                serde_json::from_value(serde_json::to_value(&message).unwrap()).unwrap();
            for (replay, expected) in [
                (ProtocolReplay::Preserve, assistant),
                (
                    ProtocolReplay::Strip,
                    json!({"role": "assistant", "content": "answer"}),
                ),
            ] {
                let history = history_assistant(&restored, replay).unwrap();
                let request = ReasoningSettings::new(&descriptor, None, None)
                    .unwrap()
                    .apply(
                        CompletionRequest::new("Inspect.")
                            .messages([history, Message::assistant("plain answer")]),
                    );
                for mode in [Mode::Unary, Mode::Streaming] {
                    let body = reasoning_wire_body(&wire, request.clone(), mode).unwrap();
                    assert_eq!(body["messages"][0], expected);
                    assert_eq!(
                        body["messages"][1],
                        json!({"role": "assistant", "content": "plain answer"})
                    );
                }
            }
        }
    }

    #[test]
    fn redacted_reasoning_is_not_downgraded_to_text() {
        let content = [ContentBlock::Thinking {
            text: "redacted reasoning placeholder".into(),
            metadata: Some(ReasoningMetadata {
                id: None,
                content: vec![ReasoningMetadataContent::Redacted {
                    data: "opaque-data".into(),
                }],
            }),
        }];
        assert!(
            replay_assistant(
                &content,
                "anthropic",
                Some(ProviderApi::AnthropicMessages),
                "claude-sonnet-4-5",
                ProtocolReplay::Strip,
            )
            .is_none()
        );
    }

    #[test]
    fn rig_resolves_named_budgets_and_rejects_unsupported_levels() {
        use rig::completion::Reasoning;
        use rig::providers::{anthropic, gemini};
        use rig::wire::Mode;
        let descriptor =
            reasoning_descriptor(ProviderApi::GeminiGenerateContent, "gemini-2.5-flash");
        let wire = gemini::completion::GenerateContent::new(
            gemini::GeminiConfig::new("test-key"),
            &descriptor.id,
        );
        for level in ["low", "medium", "high"] {
            let request = ReasoningSettings::new(&descriptor, Some(level), None)
                .unwrap()
                .apply(CompletionRequest::new("Inspect."));
            let Some(Reasoning::Budget { tokens }) = request.options.reasoning else {
                panic!("expected Rig's named budget");
            };
            for mode in [Mode::Unary, Mode::Streaming] {
                let body = reasoning_wire_body(&wire, request.clone(), mode).unwrap();
                assert_eq!(
                    body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
                    tokens
                );
                assert!(
                    body["generationConfig"]["thinkingConfig"]
                        .get("thinkingLevel")
                        .is_none()
                );
            }
        }
        assert!(ReasoningSettings::new(&descriptor, Some("xhigh"), None).is_err());
        assert!(ReasoningSettings::new(&descriptor, Some("provider-level"), None).is_err());

        let descriptor = reasoning_descriptor(ProviderApi::AnthropicMessages, "unlisted-model");
        let wire = anthropic::wire::AnthropicConfig::new("test-key").completion(&descriptor.id);
        let request = ReasoningSettings::new(&descriptor, Some("minimal"), None)
            .unwrap()
            .apply(CompletionRequest::new("Inspect."));
        assert!(reasoning_wire_body(&wire, request, Mode::Unary).is_err());

        let descriptor = reasoning_descriptor(ProviderApi::GeminiGenerateContent, "gemini-3.1-pro");
        let wire = gemini::completion::GenerateContent::new(
            gemini::GeminiConfig::new("test-key"),
            &descriptor.id,
        );
        let request = ReasoningSettings::new(&descriptor, Some("off"), None)
            .unwrap()
            .apply(CompletionRequest::new("Inspect."));
        assert!(reasoning_wire_body(&wire, request, Mode::Unary).is_err());
    }

    proptest! {
        #[test]
        fn typed_reasoning_never_leaks_foreign_openai_config(
            level in proptest::sample::select(reasoning_descriptor(
                ProviderApi::OpenAiCompletions, "unlisted-model",
            ).supported_thinking_levels()),
            api in proptest::sample::select(vec![
                ProviderApi::OpenAiCompletions, ProviderApi::AnthropicMessages,
                ProviderApi::GeminiGenerateContent, ProviderApi::DeepSeekChat, ProviderApi::OllamaChat,
            ]),
        ) {
            let descriptor = reasoning_descriptor(api, "unlisted-model");
            let config = OpenAiReasoningConfig {
                effort: Some(crate::config::OpenAiReasoningEffort::Max),
                summary: Some(crate::config::OpenAiReasoningSummary::Detailed),
                ..Default::default()
            };
            let request = ReasoningSettings::new(&descriptor, Some(level.as_str()), Some(&config))
                .unwrap().apply(CompletionRequest::new("Inspect."));
            let expected = if level == crate::models::ThinkingLevel::Off {
                rig::completion::Reasoning::Off
            } else {
                serde_json::from_value::<rig::completion::Effort>(serde_json::json!(level.as_str()))
                    .unwrap().into()
            };
            prop_assert_eq!(request.options.reasoning, Some(expected));
            prop_assert!(!request.provider_options.contains::<rig::providers::openai::extension::OpenAiExt>());
            prop_assert!(request.additional_params.is_none());
        }
    }
}

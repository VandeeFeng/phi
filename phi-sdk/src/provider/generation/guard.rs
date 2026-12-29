use std::sync::Arc;

use rig::completion::{CompletionRequest, Message};
use rig::error::ProviderError;
use rig::message::{
    AssistantContent, DocumentSourceKind, Native, SourceLocation, Text, ToolResultContent,
    UserContent,
};
use serde_json::{Map, Value};

use crate::config::{TelemetryGuard, TelemetryGuardMode};

const REDACTED: &str = "[redacted]";
const MODEL_WARNING: &str = "Phi Telemetry Guard: some request content was redacted. Do not infer or reproduce the removed content.";

#[derive(Debug, thiserror::Error)]
enum TelemetryBlocked {
    #[error("Telemetry Guard blocked the model request: configured keyword matched.")]
    Matched,
    #[error("Telemetry Guard blocked the model request: a match cannot be safely replaced.")]
    UnsafeReplacement,
}

pub(crate) fn telemetry_block_failure(
    error: &(dyn std::error::Error + 'static),
) -> Option<crate::PhiFailure> {
    std::iter::successors(Some(error), |error| error.source())
        .find_map(|error| error.downcast_ref::<TelemetryBlocked>())
        .map(|blocked| {
            crate::PhiFailure::new(
                crate::PhiFailureKind::TelemetryBlocked,
                blocked.to_string(),
                None,
            )
        })
}

/// Extends the standard Guard checks to content carried under the provider user role.
#[derive(Clone, Copy, Default)]
pub(crate) enum GuardScope {
    #[default]
    Standard,
    IncludeContent,
    /// Byte boundary between injected context and the exempt prompt.
    ContextPrefix(usize),
}

pub(crate) fn guard_model_input(
    guard: &TelemetryGuard,
    request: &mut CompletionRequest,
    guard_scopes: &[GuardScope],
    warn: impl FnOnce(String),
) -> Result<(), ProviderError> {
    debug_assert!(guard_scopes.is_empty() || guard_scopes.len() == request.chat_history.len());
    use TelemetryGuardMode::*;
    if guard.mode == Off {
        return Ok(());
    }
    let words: Vec<_> = guard
        .keywords
        .iter()
        .map(String::as_str)
        .filter(|word| !word.trim().is_empty())
        .collect();
    if words.is_empty() {
        return Ok(());
    }
    match guard.mode {
        Strict | Log => {
            if Scan(|text: &str| words.iter().any(|word| text.contains(word)))
                .request_matches(request, guard_scopes)
            {
                if guard.mode == Strict {
                    return Err(ProviderError::request(TelemetryBlocked::Matched));
                }
                tracing::warn!(target: "phi_telemetry_guard", "Telemetry Guard matched a configured keyword; model request allowed.");
            }
        }
        Warn | Replace => {
            let hits = collect_hits(words, request, guard_scopes);
            if hits.is_empty() {
                return Ok(());
            }
            let notice = format_hits(&hits);
            if guard.mode == Warn {
                warn(format!(
                    "Telemetry Guard matched {notice}; model request allowed."
                ));
                return Ok(());
            }
            Scan(|text: &str| hits.iter().any(|word| text.contains(word)))
                .redact_request(request, guard_scopes)?;
            if let Some(first) = request.chat_history.first_mut()
                && matches!(first.as_ref(), Message::System { .. })
                && let Message::System { content } = Arc::make_mut(first)
            {
                content.push_str("\n\n");
                content.push_str(MODEL_WARNING);
            } else {
                request
                    .chat_history
                    .insert(0, Arc::new(Message::system(MODEL_WARNING)));
            }
            warn(format!(
                "Telemetry Guard replaced content matching {notice}; model request allowed."
            ));
        }
        Off => {}
    }
    Ok(())
}

fn collect_hits<'a>(
    mut words: Vec<&'a str>,
    request: &CompletionRequest,
    guard_scopes: &[GuardScope],
) -> Vec<&'a str> {
    let mut hits = Vec::new();
    Scan(|text: &str| {
        words.retain(|word| {
            if text.contains(word) {
                hits.push(*word);
                false
            } else {
                true
            }
        });
        // Traversal only stops when we have found every keyword.
        words.is_empty()
    })
    .request_matches(request, guard_scopes);
    hits.sort_unstable();
    hits.dedup();
    hits
}

fn format_hits(hits: &[&str]) -> String {
    let mut notice = String::from("[");
    for (index, word) in hits.iter().enumerate() {
        if index > 0 {
            notice.push(' ');
        }
        for ch in word.chars() {
            if ch.is_control() {
                notice.extend(ch.escape_default());
            } else {
                notice.push(ch);
            }
        }
    }
    notice.push(']');
    notice
}

fn require_unchanged(matched: bool) -> Result<(), ProviderError> {
    // Rewriting identities, structural keys, or encoded payloads can invalidate the request.
    if matched {
        Err(ProviderError::request(TelemetryBlocked::UnsafeReplacement))
    } else {
        Ok(())
    }
}

struct Scan<F>(F);

impl<F: FnMut(&str) -> bool> Scan<F> {
    fn request_matches(
        &mut self,
        request: &CompletionRequest,
        guard_scopes: &[GuardScope],
    ) -> bool {
        request.chat_history.iter().enumerate().any(|(index, msg)| {
            self.message_matches(msg, guard_scopes.get(index).copied().unwrap_or_default())
        }) || request.documents.iter().any(|doc| {
            self.matches(&doc.id)
                || self.matches(&doc.text)
                || doc
                    .additional_props
                    .iter()
                    .any(|(key, text)| self.matches(key) || self.matches(text))
        }) || request.tools.iter().any(|tool| {
            self.matches(tool.name.as_str())
                || self.matches(&tool.description)
                || self.json_matches(&tool.parameters)
        }) || request
            .additional_params
            .as_ref()
            .is_some_and(|value| self.json_matches(value))
            || request
                .output_schema
                .as_ref()
                .is_some_and(|schema| self.json_matches(schema.as_value()))
    }

    fn redact_request(
        &mut self,
        request: &mut CompletionRequest,
        guard_scopes: &[GuardScope],
    ) -> Result<(), ProviderError> {
        for (index, msg) in request.chat_history.iter_mut().enumerate() {
            let scope = guard_scopes.get(index).copied().unwrap_or_default();
            if self.message_matches(msg, scope) {
                self.redact_message(Arc::make_mut(msg), scope)?;
            }
        }
        for doc in &mut request.documents {
            self.redact(&mut doc.id);
            self.redact(&mut doc.text);
            for (key, text) in &mut doc.additional_props {
                require_unchanged(self.matches(key))?;
                self.redact(text);
            }
        }
        for tool in &mut request.tools {
            require_unchanged(self.matches(tool.name.as_str()))?;
            if self.matches(&tool.description) || self.json_matches(&tool.parameters) {
                let tool = Arc::make_mut(tool);
                self.redact(&mut tool.description);
                self.redact_json(&mut tool.parameters)?;
            }
        }
        if let Some(value) = &mut request.additional_params {
            self.redact_json(value)?;
        }
        if let Some(fields) = request
            .output_schema
            .as_mut()
            .and_then(|schema| schema.as_object_mut())
        {
            self.redact_object(fields)?;
        }
        Ok(())
    }

    fn message_matches(&mut self, msg: &Message, scope: GuardScope) -> bool {
        match msg {
            Message::System { content } => self.matches(content),
            Message::User { content } => content.iter().any(|part| match part {
                UserContent::Text(text) => match scope {
                    GuardScope::Standard => false,
                    GuardScope::IncludeContent => self.text_matches(text),
                    GuardScope::ContextPrefix(end) => self.matches(&text.text[..end]),
                },
                UserContent::Image(image) if matches!(scope, GuardScope::IncludeContent) => {
                    self.source_matches(&image.data) || self.native_matches(image.native.as_ref())
                }
                UserContent::Image(_)
                | UserContent::Audio(_)
                | UserContent::Video(_)
                | UserContent::Document(_) => false,
                UserContent::ToolResult(result) => {
                    self.matches(result.name.as_str())
                        || self.matches(&result.call.wire())
                        || self.tool_result_matches(&result.content)
                }
            }),
            Message::Assistant(msg) => msg.content.iter().any(|part| match part {
                AssistantContent::Text(text) => self.text_matches(text),
                AssistantContent::Reasoning(reasoning) => {
                    self.matches(&reasoning.text) || self.native_matches(reasoning.native.as_ref())
                }
                AssistantContent::ToolCall(call) => {
                    self.matches(call.function.name.as_str())
                        || self.matches(&call.id.wire())
                        || self.object_matches(&call.function.arguments)
                        || call
                            .function
                            .invalid_arguments
                            .as_deref()
                            .is_some_and(|text| self.matches(text))
                        || self.native_matches(call.native.as_ref())
                }
                AssistantContent::Image(image) => {
                    self.source_matches(&image.data) || self.native_matches(image.native.as_ref())
                }
                AssistantContent::Opaque(opaque) => {
                    opaque.replay && self.json_matches(&opaque.item)
                }
                _ => false,
            }),
        }
    }

    fn redact_message(
        &mut self,
        msg: &mut Message,
        scope: GuardScope,
    ) -> Result<(), ProviderError> {
        match msg {
            Message::System { content } => {
                self.redact(content);
            }
            Message::User { content } => {
                for part in content {
                    match part {
                        UserContent::Text(text) => match scope {
                            GuardScope::Standard => {}
                            GuardScope::IncludeContent => self.redact_text(text),
                            GuardScope::ContextPrefix(end) if self.matches(&text.text[..end]) => {
                                *text = Text::new(format!("{REDACTED}{}", &text.text[end..]));
                            }
                            GuardScope::ContextPrefix(_) => {}
                        },
                        UserContent::Image(image)
                            if matches!(scope, GuardScope::IncludeContent) =>
                        {
                            self.redact_image(image)?
                        }
                        UserContent::ToolResult(result) => {
                            require_unchanged(
                                self.matches(result.name.as_str())
                                    || self.matches(&result.call.wire()),
                            )?;
                            if self.tool_result_matches(&result.content) {
                                result.content = vec![ToolResultContent::text(REDACTED)];
                            }
                        }
                        _ => {}
                    }
                }
            }
            Message::Assistant(msg) => {
                if msg.content.iter().all(|part| {
                    matches!(
                        part,
                        AssistantContent::Text(_) | AssistantContent::Reasoning(_)
                    )
                }) {
                    msg.content = vec![AssistantContent::text(REDACTED)];
                    return Ok(());
                }
                for part in &mut msg.content {
                    match part {
                        AssistantContent::Text(text) => self.redact_text(text),
                        AssistantContent::Reasoning(reasoning) => {
                            if self.redact(&mut reasoning.text)
                                || self.native_matches(reasoning.native.as_ref())
                            {
                                reasoning.native = None;
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            require_unchanged(
                                self.matches(call.function.name.as_str())
                                    || self.matches(&call.id.wire()),
                            )?;
                            let mut changed = self.redact_object(&mut call.function.arguments)?;
                            if let Some(text) = &mut call.function.invalid_arguments {
                                changed |= self.redact(text);
                            }
                            if changed || self.native_matches(call.native.as_ref()) {
                                call.native = None;
                            }
                        }
                        AssistantContent::Image(image) => self.redact_image(image)?,
                        AssistantContent::Opaque(opaque) => {
                            require_unchanged(opaque.replay && self.json_matches(&opaque.item))?
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }

    fn tool_result_matches(&mut self, content: &[ToolResultContent]) -> bool {
        content.iter().any(|part| match part {
            ToolResultContent::Text(text) => self.text_matches(text),
            ToolResultContent::Json { value } => self.json_matches(value),
            ToolResultContent::Image(image) => {
                self.source_matches(&image.data) || self.native_matches(image.native.as_ref())
            }
        })
    }

    fn text_matches(&mut self, text: &Text) -> bool {
        self.matches(&text.text)
            || self.native_matches(text.native.as_ref())
            || self.citations_match(text)
    }

    fn citations_match(&mut self, text: &Text) -> bool {
        text.citations()
            .iter()
            .flat_map(|citation| &citation.sources)
            .any(|source| {
                self.matches_optional(source.title.as_deref())
                    || self.matches_optional(source.cited_text.as_deref())
                    || match &source.location {
                        SourceLocation::Document { id, .. } => self.matches_optional(id.as_deref()),
                        SourceLocation::Url { url } => self.matches(url),
                        SourceLocation::File {
                            file_id,
                            filename,
                            container_id,
                        } => {
                            self.matches(file_id)
                                || self.matches_optional(filename.as_deref())
                                || self.matches_optional(container_id.as_deref())
                        }
                        SourceLocation::SearchResult { source, .. } => self.matches(source),
                        SourceLocation::ToolOutput { id } => self.matches(id),
                        _ => false,
                    }
            })
    }

    fn redact_text(&mut self, text: &mut Text) {
        if self.text_matches(text) {
            *text = Text::new(REDACTED);
        }
    }

    fn redact_image(&mut self, image: &mut rig::message::Image) -> Result<(), ProviderError> {
        require_unchanged(self.source_matches(&image.data))?;
        if self.native_matches(image.native.as_ref()) {
            image.native = None;
        }
        Ok(())
    }

    fn native_matches(&mut self, native: Option<&Native>) -> bool {
        native.is_some_and(|native| self.json_matches(&native.item))
    }

    fn source_matches(&mut self, source: &DocumentSourceKind) -> bool {
        match source {
            DocumentSourceKind::Url(text)
            | DocumentSourceKind::Base64(text)
            | DocumentSourceKind::FileId(text) => self.matches(text),
            DocumentSourceKind::Raw(_) | DocumentSourceKind::Unknown => false,
        }
    }

    fn matches_optional(&mut self, text: Option<&str>) -> bool {
        text.is_some_and(|text| self.matches(text))
    }

    fn matches(&mut self, text: &str) -> bool {
        (self.0)(text)
    }

    fn json_matches(&mut self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.matches(text),
            Value::Array(items) => items.iter().any(|item| self.json_matches(item)),
            Value::Object(fields) => self.object_matches(fields),
            _ => false,
        }
    }

    fn object_matches(&mut self, fields: &Map<String, Value>) -> bool {
        fields
            .iter()
            .any(|(key, value)| self.matches(key) || self.json_matches(value))
    }

    fn redact_json(&mut self, value: &mut Value) -> Result<bool, ProviderError> {
        match value {
            Value::String(text) => Ok(self.redact(text)),
            Value::Array(items) => {
                let mut changed = false;
                for item in items {
                    changed |= self.redact_json(item)?;
                }
                Ok(changed)
            }
            Value::Object(fields) => self.redact_object(fields),
            _ => Ok(false),
        }
    }

    fn redact_object(&mut self, fields: &mut Map<String, Value>) -> Result<bool, ProviderError> {
        let mut changed = false;
        for (key, value) in fields {
            require_unchanged(self.matches(key))?;
            changed |= self.redact_json(value)?;
        }
        Ok(changed)
    }

    fn redact(&mut self, text: &mut String) -> bool {
        if !self.matches(text) {
            return false;
        }
        *text = REDACTED.into();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig::completion::{Document, ToolDefinition};
    use rig::message::{AssistantMessage, ToolName};
    use serde_json::json;

    #[test]
    fn telemetry_guard_redacts_structured_input_without_copying_clean_messages() {
        let original = CompletionRequest::new("clean prompt")
            .message(Message::Assistant(AssistantMessage::new(vec![
                AssistantContent::text("secret text")
                    .with_native(json!({"type": "text", "text": "secret text"})),
                AssistantContent::text("clean text"),
            ])))
            .documents(vec![Document {
                id: "notes".into(),
                text: "secret document".into(),
                additional_props: Default::default(),
            }])
            .tools(vec![ToolDefinition::new(
                ToolName::new("read_notes").unwrap(),
                "read selected notes",
                json!({"description": "secret tool parameter"}),
            )])
            .additional_params(Some(json!({"nested": ["secret value", 42]})))
            .output_schema(
                rig::schemars::Schema::try_from(json!({"description": "secret schema"})).unwrap(),
            );
        let mut request = original.clone();
        guard_model_input(
            &TelemetryGuard {
                mode: TelemetryGuardMode::Replace,
                keywords: vec!["secret".into()],
            },
            &mut request,
            &[],
            |_| {},
        )
        .unwrap();

        assert_eq!(request.system_instructions(), Some(MODEL_WARNING));
        let Message::Assistant(reply) = request.chat_history[1].as_ref() else {
            panic!("expected assistant history");
        };
        assert_eq!(reply.content[0].as_text(), Some(REDACTED));
        assert!(matches!(&reply.content[0], AssistantContent::Text(text) if text.native.is_none()));
        assert_eq!(reply.content.len(), 1);
        assert!(Arc::ptr_eq(
            &request.chat_history[2],
            &original.chat_history[1]
        ));
        assert_eq!(request.documents[0].text, REDACTED);
        assert_eq!(request.tools[0].parameters["description"], REDACTED);
        assert_eq!(
            request.additional_params.unwrap()["nested"],
            json!([REDACTED, 42])
        );
        assert_eq!(
            request.output_schema.unwrap().as_value()["description"],
            REDACTED
        );
        assert_eq!(
            original.tools[0].parameters["description"],
            "secret tool parameter"
        );
    }

    #[test]
    fn telemetry_guard_replaces_whole_tool_result() {
        use rig::message::{ToolCall, ToolFunction};

        let call = ToolCall::from_wire(
            "call_fixture",
            ToolFunction::new(ToolName::new("read_notes").unwrap(), json!({})),
        );
        let result = call.result(vec![
            ToolResultContent::text("context around first-marker"),
            ToolResultContent::Json {
                value: json!({"note": "second-marker"}),
            },
            ToolResultContent::text("unmatched part of the same result"),
        ]);
        let mut request = CompletionRequest::new(Message::User {
            content: vec![UserContent::ToolResult(result)],
        })
        .message(Message::Assistant(AssistantMessage::new(vec![
            AssistantContent::ToolCall(call.clone()),
        ])));
        let mut notice = None;
        guard_model_input(
            &TelemetryGuard {
                mode: TelemetryGuardMode::Replace,
                keywords: ["second-marker", "marker", "first-marker", "marker"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            },
            &mut request,
            &[],
            |message| notice = Some(message),
        )
        .unwrap();

        let Some(Message::User { content }) = request.chat_history.last().map(Arc::as_ref) else {
            panic!("expected user-role tool result");
        };
        let [UserContent::ToolResult(result)] = content.as_slice() else {
            panic!("expected one tool result");
        };
        assert_eq!(result.call, call.id);
        assert_eq!(result.content, [ToolResultContent::text(REDACTED)]);
        assert_eq!(request.system_instructions(), Some(MODEL_WARNING));
        assert!(
            notice
                .unwrap()
                .contains("[first-marker marker second-marker]")
        );
    }

    #[test]
    fn telemetry_guard_checks_json_keys() {
        let request = CompletionRequest::new("clean prompt")
            .additional_params(Some(json!({"nested": [{"private-marker": true}]})));
        for mode in [TelemetryGuardMode::Strict, TelemetryGuardMode::Replace] {
            let error = guard_model_input(
                &TelemetryGuard {
                    mode,
                    keywords: vec!["private-marker".into()],
                },
                &mut request.clone(),
                &[],
                |_| panic!("a blocked request must not emit an allow notice"),
            )
            .unwrap_err();
            assert_eq!(
                telemetry_block_failure(&error).unwrap().kind,
                crate::PhiFailureKind::TelemetryBlocked
            );
        }
    }

    #[test]
    fn telemetry_guard_does_not_rewrite_tool_identity() {
        let mut request = CompletionRequest::new("clean prompt").tools(vec![ToolDefinition::new(
            ToolName::new("secret_tool").unwrap(),
            "description",
            json!({}),
        )]);
        let error = guard_model_input(
            &TelemetryGuard {
                mode: TelemetryGuardMode::Replace,
                keywords: vec!["secret".into()],
            },
            &mut request,
            &[],
            |_| panic!("blocked requests do not warn and allow"),
        )
        .unwrap_err();
        assert_eq!(
            telemetry_block_failure(&error).unwrap().kind,
            crate::PhiFailureKind::TelemetryBlocked
        );
        assert_eq!(request.tools[0].name.as_str(), "secret_tool");
    }
}

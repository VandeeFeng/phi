use rig::completion::{CacheRetention, CompletionRequest};
use rig::error::EncodeError;
use rig::providers::anthropic::Messages;
use rig::wire::{Body, Descriptor, Encoded, Mode, Wire};
use serde_json::Value;

pub(super) fn cache_enabled(retention: Option<CacheRetention>) -> bool {
    matches!(
        retention,
        Some(CacheRetention::Short | CacheRetention::Long)
    )
}

#[derive(Clone)]
pub(super) struct AnthropicCacheWire(pub(super) Messages);

impl Wire for AnthropicCacheWire {
    type Op = <Messages as Wire>::Op;
    type Payload = Encoded;
    type Frame = <Messages as Wire>::Frame;
    type Event = <Messages as Wire>::Event;
    type Decoder<'id> = <Messages as Wire>::Decoder<'id>;
    type Reassembler = <Messages as Wire>::Reassembler;

    fn describe(&self) -> Descriptor<'_> {
        self.0.describe()
    }

    fn encode(&self, request: CompletionRequest, mode: Mode) -> Result<Encoded, EncodeError> {
        if !cache_enabled(request.options.cache) {
            return self.0.encode(request, mode);
        }

        // Rig places the tools and system markers at the requested TTL.
        // Move its automatic marker to the same explicit tail slot pi uses.
        let mut encoded = self.0.clone().with_prompt_caching().encode(request, mode)?;
        let Body::Bytes(bytes) = encoded.request.body_mut() else {
            return Err(EncodeError::request("expected an Anthropic JSON request"));
        };
        let mut body: serde_json::Map<String, Value> =
            serde_json::from_slice(bytes).map_err(EncodeError::request)?;
        if let Some(marker) = body.remove("cache_control") {
            if let Some(message) = body
                .get_mut("messages")
                .and_then(Value::as_array_mut)
                .and_then(|messages| messages.last_mut())
                && matches!(
                    message.get("role").and_then(Value::as_str),
                    Some("user" | "system")
                )
                && let Some(block) = message
                    .get_mut("content")
                    .and_then(Value::as_array_mut)
                    .and_then(|blocks| blocks.last_mut())
                    .and_then(Value::as_object_mut)
                && matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("text" | "image" | "tool_result")
                )
            {
                block.insert("cache_control".into(), marker);
            }
            *bytes = serde_json::to_vec(&body).map_err(EncodeError::request)?;
        }
        Ok(encoded)
    }

    fn decoder<'id>(&self) -> Self::Decoder<'id> {
        self.0.decoder()
    }

    fn reassembler(&self) -> Self::Reassembler {
        self.0.reassembler()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::append_dynamic_context;
    use rig::completion::{Message, ToolDefinition};
    use rig::message::ToolName;
    use rig::operation::Completion;
    use rig::providers::anthropic::AnthropicConfig;
    use rig::wire::Operation;
    use serde_json::json;

    #[test]
    fn anthropic_cache_dynamic_context() {
        let marker = json!({"type": "ephemeral"});
        for model in ["claude-sonnet-4-5", "claude-opus-4-8"] {
            let wire = AnthropicCacheWire(AnthropicConfig::new("test-key").completion(model));
            let encode = |history, question, dynamic: Option<&str>| {
                let request = CompletionRequest::new(question)
                    .messages(append_dynamic_context(
                        history,
                        dynamic.into_iter().map(str::to_owned).collect(),
                    ))
                    .preamble("Stable instructions.")
                    .tools(vec![ToolDefinition::new(
                        ToolName::new("Read").unwrap(),
                        "Read a file",
                        json!({"type": "object"}),
                    )])
                    .max_tokens(1024)
                    .cache(CacheRetention::Short);
                let request = Completion::prepare(request, &wire.describe()).unwrap();
                let encoded = wire.encode(request, Mode::Streaming).unwrap();
                let Body::Bytes(bytes) = encoded.request.into_body() else {
                    panic!("expected JSON request");
                };
                serde_json::from_slice::<Value>(&bytes).unwrap()
            };
            let first = encode(vec![], "First question", None);
            assert_eq!(first["messages"][0]["content"][0]["cache_control"], marker);
            let history = vec![
                Message::user("First question"),
                Message::assistant("First answer"),
            ];
            for dynamic in ["context A", "context B"] {
                let next = encode(history.clone(), "Second question", Some(dynamic));
                assert!(next.get("cache_control").is_none(), "{model}");
                assert_eq!(first["tools"], next["tools"], "{model}");
                let messages = next["messages"].as_array().unwrap();
                assert_eq!(
                    messages[0],
                    json!({"role": "user", "content": [
                        {"type": "text", "text": "First question"}
                    ]})
                );
                let context = format!("[Dynamic context]\n{dynamic}");
                if model == "claude-opus-4-8" {
                    assert_eq!(first["system"], next["system"]);
                    assert!(messages[2]["content"][0].get("cache_control").is_none());
                    assert_eq!(
                        messages[3],
                        json!({"role": "system", "content": [
                            {"type": "text", "text": context, "cache_control": marker}
                        ]})
                    );
                } else {
                    assert_eq!(messages.len(), 3);
                    assert_eq!(messages[2]["content"][0]["cache_control"], marker);
                    assert_eq!(
                        next["system"][0]["text"],
                        format!("Stable instructions.\n\n{context}")
                    );
                    assert_eq!(next["system"][0]["cache_control"], marker);
                }
            }
        }
    }
}

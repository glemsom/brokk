//! OpenAI-compatible `chat/completions` SSE adapter.
//!
//! A deliberately thin client: [`build_request_body`] turns a
//! [`ProviderRequest`] into JSON, [`ChatAccumulator`] turns SSE `data:` payloads
//! into [`StreamEvent`]s, and [`ChatProvider`] wires the two to reqwest. The
//! accumulator is pure, so the wire format is testable without a network.

use std::collections::BTreeMap;

use anyhow::{anyhow, Context};
use serde_json::{json, Map, Value};
use url::Url;

use crate::config::ProviderConfig;
use crate::provider::sse::{self, SseAccumulator, SseRequest};
use crate::provider::{
    auth, decode_context_items, ChatMessage, ContextCodecError, ImagePart, Provider,
    ProviderRequest, Role, StreamEvent, ToolCall, Usage,
};

/// OpenAI-compatible chat/completions provider.
#[derive(Debug, Clone)]
pub struct ChatProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    name: String,
    model: String,
    context_window: usize,
    opencode_session: Option<String>,
}

impl ChatProvider {
    /// Builds a client, resolving the key from `config.api_key_env`.
    pub fn new(config: &ProviderConfig, session_id: &str) -> anyhow::Result<Self> {
        let api_key = auth::resolve_api_key(&config.api_key_env)?;
        let endpoint = chat_endpoint(&config.base_url);
        let client = reqwest::Client::builder()
            .build()
            .context("failed to build HTTP client")?;
        Ok(Self {
            client,
            endpoint,
            api_key,
            name: if config.name.is_empty() {
                "chat".to_string()
            } else {
                config.name.clone()
            },
            model: config.model.clone(),
            context_window: config.context_window,
            opencode_session: is_opencode_go(config).then(|| session_id.to_string()),
        })
    }
}

/// Returns true when this config targets the OpenCode Go inference endpoint.
///
/// OpenCode Go routes requests by session and rejects calls without an
/// `X-Opencode-Session` header, so the chat adapter sends one for these
/// endpoints only.
pub fn is_opencode_go(config: &ProviderConfig) -> bool {
    if config.name.to_ascii_lowercase().contains("opencode") {
        return true;
    }
    Url::parse(&config.base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host == "opencode.ai" || host.ends_with(".opencode.ai"))
}

#[async_trait::async_trait]
impl Provider for ChatProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn context_window(&self) -> usize {
        self.context_window
    }

    async fn stream(
        &self,
        request: ProviderRequest,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<StreamEvent>>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()> {
        let model = if request.model.is_empty() {
            &self.model
        } else {
            &request.model
        };
        let body = build_request_body(model, &request);
        let extra_headers = self
            .opencode_session
            .as_ref()
            .map(|session| vec![("X-Opencode-Session", session.clone())])
            .unwrap_or_default();
        let mut accumulator = ChatAccumulator::default();

        sse::drive(
            SseRequest {
                client: &self.client,
                endpoint: &self.endpoint,
                api_key: &self.api_key,
                body: &body,
                extra_headers,
            },
            &mut accumulator,
            tx,
            cancel,
        )
        .await
    }
}

/// Computes the chat/completions URL from a configured base URL.
///
/// Accepts a trailing slash, an existing `/v1`, or a bare host (to which
/// `/v1` is added). An explicit `.../chat/completions` is left untouched.
pub fn chat_endpoint(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        return base.to_string();
    }
    let path = Url::parse(base)
        .map(|url| url.path().trim_end_matches('/').to_string())
        .unwrap_or_default();
    if path.is_empty() || path == "/" {
        format!("{base}/v1/chat/completions")
    } else {
        format!("{base}/chat/completions")
    }
}

pub fn build_request_body(model: &str, request: &ProviderRequest) -> Value {
    let mut messages = Vec::with_capacity(request.messages.len() + 1);
    if !request.system.is_empty() {
        messages.push(json!({ "role": "system", "content": request.system }));
    }
    messages.extend(request.messages.iter().map(message_json));

    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });

    if !request.tools.is_empty() {
        body["tools"] = Value::Array(request.tools.iter().map(tool_json).collect());
    }
    if let Some(reasoning_effort) = request.reasoning_effort.wire_value() {
        body["reasoning_effort"] = json!(reasoning_effort);
    }

    body
}

/// Encodes conversation messages as the Chat-native working-context.
///
/// The envelope holds only the message array; the system prompt and tool
/// definitions are deliberately excluded.
pub fn encode_context(messages: &[ChatMessage]) -> Value {
    json!({
        "messages": messages.iter().map(message_json).collect::<Vec<_>>(),
    })
}

/// Parses and structurally validates a Chat-native working context.
pub fn decode_context(bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
    decode_context_items(bytes, "messages")?
        .iter()
        .enumerate()
        .map(|(index, item)| {
            decode_message(item)
                .map_err(|reason| ContextCodecError::new(format!("message {index}: {reason}")))
        })
        .collect()
}

fn decode_message(value: &Value) -> Result<ChatMessage, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "message item must be an object".to_string())?;
    let role = match object
        .get("role")
        .and_then(Value::as_str)
        .ok_or_else(|| "message item must have a string 'role'".to_string())?
    {
        "system" => Role::System,
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        other => return Err(format!("unknown role {other:?}")),
    };

    let mut content = String::new();
    let mut attachments = Vec::new();
    match object.get("content") {
        Some(Value::String(text)) => content = text.clone(),
        Some(Value::Array(parts)) => {
            for part in parts {
                let part = part
                    .as_object()
                    .ok_or_else(|| "content part must be an object".to_string())?;
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = part
                            .get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "text part requires a string 'text'".to_string())?;
                        content.push_str(text);
                    }
                    Some("image_url") => {
                        let url = part
                            .get("image_url")
                            .and_then(|image| image.get("url"))
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                "image_url part requires a string 'image_url.url'".to_string()
                            })?;
                        attachments.push(ImagePart::from_data_url(url)?);
                    }
                    Some(other) => return Err(format!("unknown content part type {other:?}")),
                    None => return Err("content part requires a string 'type'".to_string()),
                }
            }
        }
        Some(_) => return Err("'content' must be a string or an array of parts".to_string()),
        None => {}
    }

    let mut tool_calls = Vec::new();
    if let Some(calls) = object.get("tool_calls") {
        let calls = calls
            .as_array()
            .ok_or_else(|| "'tool_calls' must be an array".to_string())?;
        for call in calls {
            let call = call
                .as_object()
                .ok_or_else(|| "tool call must be an object".to_string())?;
            if let Some(kind) = call.get("type").and_then(Value::as_str) {
                if kind != "function" {
                    return Err(format!("unsupported tool call type {kind:?}"));
                }
            }
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "tool call requires a non-empty string 'id'".to_string())?;
            let function = call
                .get("function")
                .and_then(Value::as_object)
                .ok_or_else(|| "tool call requires a 'function' object".to_string())?;
            let name = function
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| "tool call function requires a non-empty 'name'".to_string())?;
            let arguments = function
                .get("arguments")
                .and_then(Value::as_str)
                .ok_or_else(|| "tool call function requires string 'arguments'".to_string())?;
            tool_calls.push(ToolCall::new(id, name, arguments));
        }
    }

    if object.get("content").is_none() && tool_calls.is_empty() {
        return Err("message must have 'content' or 'tool_calls'".to_string());
    }

    let tool_call_id = match object.get("tool_call_id") {
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(Value::Null) | None => None,
        Some(_) => return Err("'tool_call_id' must be a non-empty string".to_string()),
    };
    if role == Role::Tool && tool_call_id.is_none() {
        return Err("tool message requires 'tool_call_id'".to_string());
    }

    Ok(ChatMessage {
        role,
        content,
        tool_calls,
        tool_call_id,
        attachments,
    })
}

fn message_json(message: &ChatMessage) -> Value {
    let mut object = Map::new();
    object.insert("role".to_string(), json!(message.role.as_str()));

    if message.role == Role::Assistant && !message.tool_calls.is_empty() {
        if !message.content.is_empty() {
            object.insert("content".to_string(), json!(message.content));
        }
        let calls: Vec<Value> = message.tool_calls.iter().map(tool_call_json).collect();
        object.insert("tool_calls".to_string(), Value::Array(calls));
    } else if message.role == Role::User && !message.attachments.is_empty() {
        let mut parts = Vec::with_capacity(message.attachments.len() + 1);
        if !message.content.is_empty() {
            parts.push(json!({ "type": "text", "text": message.content }));
        }
        for image in &message.attachments {
            parts.push(json!({
                "type": "image_url",
                "image_url": { "url": image.data_url() },
            }));
        }
        object.insert("content".to_string(), Value::Array(parts));
    } else {
        object.insert("content".to_string(), json!(message.content));
        if message.role == Role::Tool {
            if let Some(call_id) = &message.tool_call_id {
                object.insert("tool_call_id".to_string(), json!(call_id));
            }
        }
    }

    Value::Object(object)
}

fn tool_call_json(call: &ToolCall) -> Value {
    json!({
        "id": call.id,
        "type": "function",
        "function": { "name": call.name, "arguments": call.arguments },
    })
}

fn tool_json(tool: &crate::provider::ToolDefinition) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
        },
    })
}

/// Accumulates SSE `data:` payloads into complete [`StreamEvent`]s.
///
/// The accumulator is pure, so the HTTP layer only forwards `message.data`
/// into [`push_data`](Self::push_data).
#[derive(Debug, Default)]
pub struct ChatAccumulator {
    tool_calls: BTreeMap<usize, PartialToolCall>,
    done: bool,
}

#[derive(Debug, Default)]
struct PartialToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

impl ChatAccumulator {
    /// Feeds one SSE `data:` payload and returns the events it completes.
    ///
    /// Malformed JSON and unknown fields are skipped. A provider error payload
    /// returns an error with the provider's message.
    pub fn push_data(&mut self, data: &str) -> anyhow::Result<Vec<StreamEvent>> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed == "[DONE]" {
            return Ok(self.finish());
        }

        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "skipping malformed provider SSE chunk");
                return Ok(Vec::new());
            }
        };

        if value.get("error").is_some() {
            return Err(provider_error(&value));
        }

        let mut events = Vec::new();

        if let Some(first) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        {
            if let Some(delta) = first.get("delta") {
                if let Some(content) = delta.get("content").and_then(Value::as_str) {
                    if !content.is_empty() {
                        events.push(StreamEvent::TextDelta(content.to_string()));
                    }
                }
                if let Some(refusal) = delta.get("refusal").and_then(Value::as_str) {
                    if !refusal.is_empty() {
                        events.push(StreamEvent::Refusal(refusal.to_string()));
                    }
                }
                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for call in tool_calls {
                        self.push_tool_call(call);
                    }
                }
            }

            let finish_reason = first.get("finish_reason").and_then(Value::as_str);
            if finish_reason == Some("content_filter") {
                events.push(StreamEvent::Refusal("content_filter".to_string()));
            }
            let finished = first
                .get("finish_reason")
                .map(|reason| !reason.is_null())
                .unwrap_or(false);
            if finished {
                events.extend(self.take_tool_calls());
            }
        }

        if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
            events.push(StreamEvent::Usage(usage_from(usage)));
        }

        Ok(events)
    }

    /// Finishes the stream: emits any remaining tool calls and one `Done`.
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        let mut events = self.take_tool_calls();
        if !self.done {
            self.done = true;
            events.push(StreamEvent::Done);
        }
        events
    }

    fn push_tool_call(&mut self, call: &Value) {
        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        let entry = self.tool_calls.entry(index).or_default();

        if let Some(id) = call.get("id").and_then(Value::as_str) {
            if !id.is_empty() {
                entry.id = Some(id.to_string());
            }
        }

        if let Some(function) = call.get("function") {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                entry.name.push_str(name);
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                entry.arguments.push_str(arguments);
            }
        }
    }

    fn take_tool_calls(&mut self) -> Vec<StreamEvent> {
        std::mem::take(&mut self.tool_calls)
            .into_iter()
            .map(|(index, partial)| {
                StreamEvent::ToolCall(ToolCall::new(
                    partial.id.unwrap_or_else(|| format!("call_{index}")),
                    partial.name,
                    partial.arguments,
                ))
            })
            .collect()
    }
}

impl SseAccumulator for ChatAccumulator {
    fn push_message(&mut self, _event: &str, data: &str) -> anyhow::Result<Vec<StreamEvent>> {
        self.push_data(data)
    }
}

fn usage_from(usage: &Value) -> Usage {
    let cached_tokens = usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_u64);

    Usage {
        input_tokens: usage
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cached_tokens,
    }
}

fn provider_error(value: &Value) -> anyhow::Error {
    let error = value.get("error").unwrap_or(value);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .or_else(|| value.get("message").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string());
    anyhow!(
        "provider error: {}",
        crate::provider::redact_credentials(&message)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ChatMessage, ProviderRequest, Role, ToolDefinition};
    use serde_json::json;

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "gpt-test".to_string(),
            system: "You are Brokk.".to_string(),
            messages: vec![
                ChatMessage::text(Role::User, "hello"),
                ChatMessage {
                    role: Role::Assistant,
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "call_1".to_string(),
                        name: "bash".to_string(),
                        arguments: r#"{"command":"ls"}"#.to_string(),
                    }],
                    tool_call_id: None,
                    attachments: Vec::new(),
                },
                ChatMessage::tool_result("call_1", "file.txt"),
            ],
            tools: vec![ToolDefinition {
                name: "bash".to_string(),
                description: "Run a command".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": { "command": { "type": "string" } },
                }),
            }],
            reasoning_effort: crate::config::ReasoningEffort::Auto,
        }
    }

    #[test]
    fn endpoint_handles_trailing_slash_and_v1() {
        assert_eq!(
            chat_endpoint("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_endpoint("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_endpoint("https://api.openai.com"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_endpoint("https://example.com/api/v1/chat/completions"),
            "https://example.com/api/v1/chat/completions"
        );
    }

    #[test]
    fn detects_opencode_go_by_name_or_host() {
        let named = ProviderConfig {
            name: "opencode-go".to_string(),
            ..Default::default()
        };
        assert!(is_opencode_go(&named));

        let hosted = ProviderConfig {
            name: "custom".to_string(),
            base_url: "https://opencode.ai/zen/go/v1".to_string(),
            ..Default::default()
        };
        assert!(is_opencode_go(&hosted));

        let unrelated = ProviderConfig {
            name: "custom".to_string(),
            base_url: "https://notopencode.ai/v1".to_string(),
            ..Default::default()
        };
        assert!(!is_opencode_go(&unrelated));
    }

    #[test]
    fn opencode_provider_carries_the_session_header_value() {
        let variable = "BROKK_TEST_OPENCODE_SESSION_KEY";
        std::env::set_var(variable, "test-key");
        let config = ProviderConfig {
            name: "opencode-go".to_string(),
            api_key_env: variable.to_string(),
            ..Default::default()
        };

        let provider = ChatProvider::new(&config, "session-123").unwrap();

        std::env::remove_var(variable);
        assert_eq!(provider.opencode_session.as_deref(), Some("session-123"));
    }

    #[test]
    fn request_body_serializes_system_history_tools_and_roles() {
        let body = build_request_body("gpt-test", &request());
        let messages = body["messages"].as_array().unwrap();

        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "You are Brokk.");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "hello");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[2]["tool_calls"][0]["type"], "function");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(
            messages[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"command":"ls"}"#
        );
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call_1");
        assert_eq!(messages[3]["content"], "file.txt");

        let tool = &body["tools"][0];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["function"]["name"], "bash");
        assert_eq!(tool["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn request_body_includes_reasoning_effort_only_when_explicit() {
        use crate::config::ReasoningEffort;

        for (effort, expected) in [
            (ReasoningEffort::Auto, None),
            (ReasoningEffort::None, Some("none")),
            (ReasoningEffort::Low, Some("low")),
            (ReasoningEffort::Medium, Some("medium")),
            (ReasoningEffort::High, Some("high")),
        ] {
            let mut request = request();
            request.reasoning_effort = effort;
            let body = build_request_body("gpt-test", &request);
            assert_eq!(
                body.get("reasoning_effort").and_then(Value::as_str),
                expected,
                "unexpected body for {effort}"
            );
            assert_eq!(
                body.as_object().unwrap().contains_key("reasoning_effort"),
                expected.is_some()
            );
        }
    }

    #[test]
    fn user_images_serialize_as_content_parts_with_data_urls() {
        let mut request = request();
        request.messages = vec![ChatMessage::user_with_images(
            "what is this?",
            vec![crate::provider::ImagePart {
                mime: "image/png".to_string(),
                data_base64: "aGVsbG8=".to_string(),
            }],
        )];

        let body = build_request_body("gpt-test", &request);
        let message = &body["messages"][1];

        assert_eq!(message["role"], "user");
        assert_eq!(message["content"][0]["type"], "text");
        assert_eq!(message["content"][0]["text"], "what is this?");
        assert_eq!(message["content"][1]["type"], "image_url");
        assert_eq!(
            message["content"][1]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
        assert!(message["content"].is_array());
    }

    #[test]
    fn harness_system_note_renders_in_the_non_user_system_position() {
        let mut request = request();
        let note = crate::meter::format_status_line(&crate::meter::MeterSnapshot {
            turn: 1,
            context_tokens: 100,
            context_window: 200_000,
            input_tokens: 100,
            cached_input_tokens: 0,
            output_tokens: 10,
            elapsed: std::time::Duration::ZERO,
            estimated_cost: None,
        });
        request
            .messages
            .push(ChatMessage::text(Role::System, note.clone()));

        let body = build_request_body("gpt-test", &request);
        let messages = body["messages"].as_array().unwrap();
        let last = messages.last().unwrap();

        assert_eq!(last["role"], "system");
        assert_eq!(last["content"], note);
        assert_ne!(last["role"], "user");
        assert_ne!(last["role"], "assistant");
    }

    #[test]
    fn text_only_messages_keep_string_content() {
        let body = build_request_body("gpt-test", &request());
        assert_eq!(body["messages"][1]["content"], "hello");
        assert!(body["messages"][1]["content"].is_string());
    }

    fn context_messages() -> Vec<ChatMessage> {
        vec![
            ChatMessage::text(Role::User, "hello"),
            ChatMessage::text(Role::System, "[harness] note"),
            ChatMessage::user_with_images(
                "what is this?",
                vec![crate::provider::ImagePart {
                    mime: "image/png".to_string(),
                    data_base64: "aGVsbG8=".to_string(),
                }],
            ),
            ChatMessage {
                role: Role::Assistant,
                content: "checking".to_string(),
                tool_calls: vec![
                    ToolCall {
                        id: "call_1".to_string(),
                        name: "bash".to_string(),
                        arguments: r#"{"command":"ls"}"#.to_string(),
                    },
                    ToolCall {
                        id: "call_2".to_string(),
                        name: "bash".to_string(),
                        arguments: r#"{"command":"pwd"}"#.to_string(),
                    },
                ],
                tool_call_id: None,
                attachments: Vec::new(),
            },
            ChatMessage::tool_result("call_1", "file.txt"),
            ChatMessage::tool_result("call_2", "/work"),
        ]
    }

    #[test]
    fn context_codec_round_trips_messages_in_native_chat_shape() {
        let messages = context_messages();
        let encoded = encode_context(&messages);
        let items = encoded["messages"].as_array().unwrap();
        assert_eq!(items.len(), messages.len());
        assert!(encoded.get("system").is_none());
        assert!(encoded.get("tools").is_none());
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[0]["content"], "hello");
        assert!(items[0]["content"].is_string());
        assert_eq!(items[1]["role"], "system");
        assert_eq!(items[1]["content"], "[harness] note");
        assert_eq!(items[2]["content"][0]["type"], "text");
        assert_eq!(items[2]["content"][1]["type"], "image_url");
        assert_eq!(
            items[2]["content"][1]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
        assert_eq!(items[3]["role"], "assistant");
        assert_eq!(items[3]["content"], "checking");
        assert_eq!(items[3]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(items[3]["tool_calls"][1]["id"], "call_2");
        assert_eq!(items[4]["role"], "tool");
        assert_eq!(items[4]["tool_call_id"], "call_1");
        assert_eq!(items[5]["tool_call_id"], "call_2");

        let bytes = serde_json::to_vec(&encoded).unwrap();
        assert_eq!(decode_context(&bytes).unwrap(), messages);
    }

    #[test]
    fn context_codec_round_trips_tool_call_only_assistant_message() {
        let messages = vec![ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "call_1".to_string(),
                name: "bash".to_string(),
                arguments: "{}".to_string(),
            }],
            tool_call_id: None,
            attachments: Vec::new(),
        }];
        let bytes = serde_json::to_vec(&encode_context(&messages)).unwrap();
        assert_eq!(decode_context(&bytes).unwrap(), messages);
    }

    #[test]
    fn context_decode_rejects_malformed_json_and_invalid_shapes() {
        let cases: &[&[u8]] = &[
            b"not json",
            b"[]",
            b"{}",
            br#"{"messages":{}}"#,
            br#"{"messages":[{"role":"bogus","content":"x"}]}"#,
            br#"{"messages":[{"role":"user","content":42}]}"#,
            br#"{"messages":[{"role":"tool","content":"x"}]}"#,
            br#"{"messages":[{"role":"assistant","tool_calls":[{"id":"","type":"function","function":{"name":"bash","arguments":"{}"}}]}]}"#,
            br#"{"messages":[{"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"bash","arguments":5}}]}]}"#,
            br#"{"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.com/x.png"}}]}]}"#,
            br#"{"messages":[{"role":"user","content":[{"type":"unknown","text":"x"}]}]}"#,
            br#"{"messages":[{"role":"user","content":[{"type":"text"}]}]}"#,
        ];
        for bytes in cases {
            assert!(
                decode_context(bytes).is_err(),
                "should reject {}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    #[test]
    fn accumulates_plain_text_deltas_and_done() {
        let mut accumulator = ChatAccumulator::default();
        assert_eq!(
            accumulator
                .push_data(r#"{"choices":[{"delta":{"content":"Hel"}}]}"#)
                .unwrap(),
            vec![StreamEvent::TextDelta("Hel".to_string())]
        );
        assert_eq!(
            accumulator
                .push_data(r#"{"choices":[{"delta":{"content":"lo"}}]}"#)
                .unwrap(),
            vec![StreamEvent::TextDelta("lo".to_string())]
        );
        assert_eq!(
            accumulator.push_data("[DONE]").unwrap(),
            vec![StreamEvent::Done]
        );
    }

    #[test]
    fn aggregates_multiple_tool_calls_with_fragmented_arguments() {
        let mut accumulator = ChatAccumulator::default();
        accumulator
            .push_data(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"bash","arguments":"{\"command\":"}},{"index":1,"id":"call_b","function":{"name":"bash","arguments":"{\"command\":"}}]}}]}"#,
            )
            .unwrap();
        accumulator
            .push_data(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}},{"index":1,"function":{"arguments":"\"pwd\"}"}}]}}]}"#,
            )
            .unwrap();

        let events = accumulator.push_data("[DONE]").unwrap();

        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "call_a".to_string(),
                    name: "bash".to_string(),
                    arguments: r#"{"command":"ls"}"#.to_string(),
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "call_b".to_string(),
                    name: "bash".to_string(),
                    arguments: r#"{"command":"pwd"}"#.to_string(),
                }),
                StreamEvent::Done,
            ]
        );
    }

    /// A model that emits a malformed call must not be able to poison history:
    /// the stored arguments are always a JSON object.
    #[test]
    fn malformed_streamed_arguments_are_normalized_before_storage() {
        let mut accumulator = ChatAccumulator::default();
        let malformed = r#"{"command":"ls -la","description":"Lyt"#;
        let chunk = json!({
            "choices": [{
                "delta": { "tool_calls": [{
                    "index": 0,
                    "id": "call_bad",
                    "function": { "name": "bash", "arguments": malformed },
                }] },
                "finish_reason": "tool_calls",
            }],
        });
        let events = accumulator.push_data(&chunk.to_string()).unwrap();

        assert_eq!(
            events,
            vec![StreamEvent::ToolCall(ToolCall::new(
                "call_bad", "bash", malformed
            ))]
        );
    }

    #[test]
    fn flushes_tool_calls_on_finish_reason_without_duplicates() {
        let mut accumulator = ChatAccumulator::default();
        accumulator
            .push_data(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"bash","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
            )
            .unwrap();

        let events = accumulator.push_data("[DONE]").unwrap();

        assert_eq!(
            events,
            vec![StreamEvent::Done],
            "the call was already flushed at finish_reason"
        );
    }

    #[test]
    fn parses_usage_including_cached_tokens() {
        let mut accumulator = ChatAccumulator::default();
        let events = accumulator
            .push_data(
                r#"{"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34,"prompt_tokens_details":{"cached_tokens":5}}}"#,
            )
            .unwrap();

        assert_eq!(
            events,
            vec![StreamEvent::Usage(Usage {
                input_tokens: 12,
                output_tokens: 34,
                cached_tokens: Some(5),
            })]
        );
    }

    #[test]
    fn usage_without_cache_details_still_parses() {
        let mut accumulator = ChatAccumulator::default();
        let events = accumulator
            .push_data(r#"{"usage":{"prompt_tokens":1,"completion_tokens":2}}"#)
            .unwrap();

        assert_eq!(
            events,
            vec![StreamEvent::Usage(Usage {
                input_tokens: 1,
                output_tokens: 2,
                cached_tokens: None,
            })]
        );
    }

    #[test]
    fn malformed_chunks_are_skipped_without_panicking() {
        let mut accumulator = ChatAccumulator::default();

        assert!(accumulator.push_data("not json").unwrap().is_empty());
        assert!(accumulator
            .push_data(r#"{"unexpected":true}"#)
            .unwrap()
            .is_empty());
        assert_eq!(
            accumulator.push_data("[DONE]").unwrap(),
            vec![StreamEvent::Done]
        );
    }

    #[test]
    fn provider_error_payload_becomes_a_readable_error() {
        let mut accumulator = ChatAccumulator::default();

        let error = accumulator
            .push_data(
                r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#,
            )
            .unwrap_err()
            .to_string();

        assert!(error.contains("Incorrect API key provided"), "{error}");
        assert!(error.starts_with("provider error:"), "{error}");
    }

    #[test]
    fn provider_error_payload_redacts_credentials_but_keeps_message() {
        let mut accumulator = ChatAccumulator::default();

        let error = accumulator
            .push_data(
                r#"{"error":{"message":"Incorrect API key provided: sk-live-SECRET123456 Authorization: Bearer sk-live-OTHER123456","type":"invalid_request_error"}}"#,
            )
            .unwrap_err()
            .to_string();

        assert!(error.contains("Incorrect API key provided"), "{error}");
        assert!(error.starts_with("provider error:"), "{error}");
        assert!(!error.contains("SECRET123456"), "{error}");
        assert!(!error.contains("OTHER123456"), "{error}");
    }

    #[test]
    fn finish_emits_remaining_tool_calls_and_done_once() {
        let mut accumulator = ChatAccumulator::default();
        accumulator
            .push_data(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"bash","arguments":"{}"}}]}}]}"#,
            )
            .unwrap();

        let first = accumulator.finish();
        let second = accumulator.finish();

        assert_eq!(
            first,
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "call_a".to_string(),
                    name: "bash".to_string(),
                    arguments: "{}".to_string(),
                }),
                StreamEvent::Done,
            ]
        );
        assert!(second.is_empty());
    }
}

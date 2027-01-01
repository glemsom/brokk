//! OpenAI-compatible Responses API SSE adapter and GitHub Copilot support.
//!
//! The Responses wire format differs from `chat/completions` in two important
//! ways: history is a flat list of typed *input items* rather than role
//! messages, and tool-call arguments stream through a separate event family.
//! [`build_request_body`] handles the former; [`ResponsesAccumulator`] the
//! latter. Both are pure, so the wire format is testable without a network.
//!
//! GitHub Copilot speaks the Responses format at `https://api.githubcopilot.com`
//! (append `/responses`), authenticated with the token from `gh auth token`.
//! Copilot presets additionally send the headers Copilot's gateway expects
//! ([`copilot_headers`]); ordinary Responses endpoints only need a bearer key.

use std::collections::{BTreeMap, HashSet};

use anyhow::{anyhow, Context};
use serde_json::{json, Value};

use crate::config::{ProviderConfig, WireFormat};
use crate::provider::sse::{self, SseAccumulator, SseRequest};
use crate::provider::{
    auth, decode_context_items, ChatMessage, ContextCodecError, ImagePart, Provider,
    ProviderRequest, Role, StreamEvent, ToolCall, Usage,
};

/// Integration id Copilot's gateway requires. `copilot-developer-cli` is
/// accepted for both OAuth and personal-access tokens.
pub const COPILOT_INTEGRATION_ID: &str = "copilot-developer-cli";

pub const COPILOT_EDITOR_VERSION: &str = concat!("brokk/", env!("CARGO_PKG_VERSION"));

/// Copilot requires a non-empty `X-Initiator`; Brokk requests are user-driven.
pub const COPILOT_INITIATOR: &str = "user";

/// Returns the headers Copilot's model gateway requires.
///
/// These are sent only for Copilot presets; a normal Responses endpoint (for
/// example OpenAI) authenticates with a plain bearer token.
pub fn copilot_headers() -> Vec<(&'static str, String)> {
    vec![
        ("Copilot-Integration-Id", COPILOT_INTEGRATION_ID.to_string()),
        ("Editor-Version", COPILOT_EDITOR_VERSION.to_string()),
        ("X-Initiator", COPILOT_INITIATOR.to_string()),
    ]
}

/// Responses API provider, optionally configured for GitHub Copilot.
#[derive(Debug, Clone)]
pub struct ResponsesProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    name: String,
    model: String,
    context_window: usize,
    copilot: bool,
}

impl ResponsesProvider {
    /// Builds a client, resolving the key from the environment or `gh`.
    pub fn new(config: &ProviderConfig) -> anyhow::Result<Self> {
        let api_key = auth::resolve_provider_key(config)?;
        let endpoint = responses_endpoint(&config.base_url);
        let client = reqwest::Client::builder()
            .build()
            .context("failed to build HTTP client")?;
        Ok(Self {
            client,
            endpoint,
            api_key,
            name: if config.name.is_empty() {
                "responses".to_string()
            } else {
                config.name.clone()
            },
            model: config.model.clone(),
            context_window: config.context_window,
            copilot: auth::is_copilot_preset(config),
        })
    }

    /// The endpoint this provider will POST to (useful for diagnostics).
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

#[async_trait::async_trait]
impl Provider for ResponsesProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn context_window(&self) -> usize {
        self.context_window
    }

    fn wire_format(&self) -> WireFormat {
        WireFormat::Responses
    }

    fn encode_context(&self, messages: &[ChatMessage]) -> Value {
        encode_context(messages)
    }

    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
        decode_context(bytes)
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
        let extra_headers: Vec<(&str, String)> = if self.copilot {
            copilot_headers()
        } else {
            Vec::new()
        };
        let mut accumulator = ResponsesAccumulator::default();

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

/// Computes the Responses URL from a configured base URL.
///
/// The endpoint is `POST {base}/responses`, so a base that already ends in
/// `/responses` is left untouched and a trailing slash is ignored. Unlike
/// [`crate::provider::chat::chat_endpoint`], no `/v1` is invented: Copilot uses
/// a bare host (`https://api.githubcopilot.com`), while OpenAI users configure
/// `https://api.openai.com/v1`.
pub fn responses_endpoint(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/responses") {
        base.to_string()
    } else {
        format!("{base}/responses")
    }
}

pub fn build_request_body(model: &str, request: &ProviderRequest) -> Value {
    let mut input = Vec::new();
    for message in &request.messages {
        push_message(&mut input, message);
    }

    let mut body = json!({
        "model": model,
        "instructions": request.system,
        "input": input,
        "stream": true,
        "store": false,
    });

    if !request.tools.is_empty() {
        body["tools"] = Value::Array(request.tools.iter().map(tool_json).collect());
    }
    if let Some(reasoning_effort) = request.reasoning_effort.wire_value() {
        body["reasoning"] = json!({ "effort": reasoning_effort });
    }

    body
}

/// Encodes conversation messages as the Responses-native working
/// context.
///
/// The envelope holds only the flat `input` item array; the system prompt and
/// tool definitions are deliberately excluded.
pub fn encode_context(messages: &[ChatMessage]) -> Value {
    let mut input = Vec::new();
    for message in messages {
        push_message(&mut input, message);
    }
    json!({ "input": input })
}

/// Parses and structurally validates an edited Responses-native working
/// context, regrouping flat assistant/function-call items back into internal
/// [`ChatMessage`] grouping.
pub fn decode_context(bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
    let items = decode_context_items(bytes, "input")?;
    let mut messages = Vec::new();
    for (index, item) in items.iter().enumerate() {
        decode_item(&mut messages, item)
            .map_err(|reason| ContextCodecError::new(format!("input item {index}: {reason}")))?;
    }
    Ok(messages)
}

fn decode_item(messages: &mut Vec<ChatMessage>, value: &Value) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| "input item must be an object".to_string())?;
    let item_type = match object.get("type") {
        Some(Value::String(kind)) if !kind.is_empty() => Some(kind.as_str()),
        Some(Value::String(_)) => return Err("'type' must be a non-empty string".to_string()),
        Some(Value::Null) | None => None,
        Some(_) => return Err("'type' must be a string".to_string()),
    };
    match item_type {
        Some("function_call") => decode_function_call(messages, object),
        Some("function_call_output") => decode_function_call_output(messages, object),
        Some("message") | None => decode_role_item(messages, object),
        Some(other) => Err(format!("unknown input item type {other:?}")),
    }
}

fn decode_role_item(
    messages: &mut Vec<ChatMessage>,
    object: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let role =
        match object.get("role").and_then(Value::as_str).ok_or_else(|| {
            "input item must have a string 'role' or recognized 'type'".to_string()
        })? {
            "system" => Role::System,
            "user" => Role::User,
            "assistant" => Role::Assistant,
            other => return Err(format!("unknown role {other:?}")),
        };
    let parts = object
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| "role item requires a 'content' array".to_string())?;
    if parts.is_empty() {
        return Err("role item 'content' array must not be empty".to_string());
    }
    let mut content = String::new();
    let mut attachments = Vec::new();
    for part in parts {
        let part = part
            .as_object()
            .ok_or_else(|| "content part must be an object".to_string())?;
        let kind = part
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "content part requires a string 'type'".to_string())?;
        match (role, kind) {
            (Role::System | Role::User, "input_text") | (Role::Assistant, "output_text") => {
                let text = part
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("{kind} part requires a string 'text'"))?;
                content.push_str(text);
            }
            (Role::User, "input_image") => {
                let url = part
                    .get("image_url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "input_image part requires a string 'image_url'".to_string())?;
                attachments.push(ImagePart::from_data_url(url)?);
            }
            (_, other) => {
                return Err(format!(
                    "unsupported content part type {other:?} for role {:?}",
                    role.as_str()
                ))
            }
        }
    }
    messages.push(ChatMessage {
        role,
        content,
        tool_calls: Vec::new(),
        tool_call_id: None,
        attachments,
    });
    Ok(())
}

fn decode_function_call(
    messages: &mut Vec<ChatMessage>,
    object: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if object.contains_key("role") {
        return Err("function_call item must not have a 'role'".to_string());
    }
    let call_id = required_string(object, "call_id", "function_call")?;
    let name = required_string(object, "name", "function_call")?;
    let arguments = object
        .get("arguments")
        .and_then(Value::as_str)
        .ok_or_else(|| "function_call requires string 'arguments'".to_string())?;
    let call = ToolCall::new(call_id, name, arguments);
    match messages.last_mut() {
        Some(last) if last.role == Role::Assistant => last.tool_calls.push(call),
        _ => messages.push(ChatMessage {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![call],
            tool_call_id: None,
            attachments: Vec::new(),
        }),
    }
    Ok(())
}

fn decode_function_call_output(
    messages: &mut Vec<ChatMessage>,
    object: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if object.contains_key("role") {
        return Err("function_call_output item must not have a 'role'".to_string());
    }
    let call_id = required_string(object, "call_id", "function_call_output")?;
    let output = object
        .get("output")
        .and_then(Value::as_str)
        .ok_or_else(|| "function_call_output requires string 'output'".to_string())?;
    messages.push(ChatMessage::tool_result(call_id, output));
    Ok(())
}

fn required_string<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
    item: &str,
) -> Result<&'a str, String> {
    object
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{item} requires a non-empty string '{field}'"))
}

fn push_message(input: &mut Vec<Value>, message: &ChatMessage) {
    match message.role {
        Role::System => {
            input.push(json!({
                "role": "system",
                "content": [{ "type": "input_text", "text": message.content }],
            }));
        }
        Role::User => {
            if message.attachments.is_empty() {
                input.push(json!({
                    "role": "user",
                    "content": [{ "type": "input_text", "text": message.content }],
                }));
            } else {
                let mut content = Vec::with_capacity(message.attachments.len() + 1);
                if !message.content.is_empty() {
                    content.push(json!({ "type": "input_text", "text": message.content }));
                }
                for image in &message.attachments {
                    content.push(json!({
                        "type": "input_image",
                        "image_url": image.data_url(),
                    }));
                }
                input.push(json!({
                    "role": "user",
                    "content": content,
                }));
            }
        }
        Role::Assistant => {
            if !message.content.is_empty() {
                input.push(json!({
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": message.content }],
                }));
            }
            for call in &message.tool_calls {
                input.push(json!({
                    "type": "function_call",
                    "call_id": call.id,
                    "name": call.name,
                    "arguments": call.arguments,
                }));
            }
        }
        Role::Tool => {
            input.push(json!({
                "type": "function_call_output",
                "call_id": message.tool_call_id.clone().unwrap_or_default(),
                "output": message.content,
            }));
        }
    }
}

fn tool_json(tool: &crate::provider::ToolDefinition) -> Value {
    json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
    })
}

/// Accumulates Responses SSE events into complete [`StreamEvent`]s.
///
/// Function calls are keyed by their output-item id so fragmented argument
/// deltas from multiple calls interleave safely. Malformed payloads and unknown
/// events are skipped; provider failures produce a readable error.
#[derive(Debug, Default)]
pub struct ResponsesAccumulator {
    calls: BTreeMap<String, PartialCall>,
    emitted: HashSet<String>,
    done: bool,
}

#[derive(Debug, Default)]
struct PartialCall {
    call_id: Option<String>,
    name: String,
    arguments: String,
}

impl ResponsesAccumulator {
    pub fn push_event(&mut self, event: &str, data: &str) -> anyhow::Result<Vec<StreamEvent>> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "skipping malformed Responses SSE payload");
                return Ok(Vec::new());
            }
        };

        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty())
            .unwrap_or(event);

        let mut events = Vec::new();
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        events.push(StreamEvent::TextDelta(delta.to_string()));
                    }
                }
            }
            "response.refusal.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                    if !delta.is_empty() {
                        events.push(StreamEvent::Refusal(delta.to_string()));
                    }
                }
            }
            "response.output_item.added" => self.register_item(&value),
            "response.function_call_arguments.delta" => {
                if let (Some(item_id), Some(delta)) = (
                    value.get("item_id").and_then(Value::as_str),
                    value.get("delta").and_then(Value::as_str),
                ) {
                    self.calls
                        .entry(item_id.to_string())
                        .or_default()
                        .arguments
                        .push_str(delta);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    if let Some(call) = self.complete_item(item, &value) {
                        events.push(StreamEvent::ToolCall(call));
                    }
                }
            }
            "response.completed" => {
                if let Some(refusal) = value
                    .get("response")
                    .and_then(|response| response.get("refusal"))
                    .or_else(|| value.get("refusal"))
                    .and_then(Value::as_str)
                {
                    if !refusal.is_empty() {
                        events.push(StreamEvent::Refusal(refusal.to_string()));
                    }
                }
                events.extend(self.take_unemitted());
                if let Some(usage) = value
                    .get("response")
                    .and_then(|response| response.get("usage"))
                    .or_else(|| value.get("usage"))
                {
                    events.push(StreamEvent::Usage(usage_from(usage)));
                }
                if !self.done {
                    self.done = true;
                    events.push(StreamEvent::Done);
                }
            }
            "response.failed" => return Err(response_failed_error(&value)),
            "error" => return Err(top_level_error(&value)),
            _ => {}
        }

        Ok(events)
    }

    /// Finishes the stream: emits any remaining tool calls and one `Done`.
    pub fn finish(&mut self) -> Vec<StreamEvent> {
        let mut events = self.take_unemitted();
        if !self.done {
            self.done = true;
            events.push(StreamEvent::Done);
        }
        events
    }

    fn register_item(&mut self, envelope: &Value) {
        let Some(item) = envelope.get("item") else {
            return;
        };
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let key = item_key(item, envelope);
        if key.is_empty() || self.emitted.contains(&key) {
            return;
        }
        let entry = self.calls.entry(key).or_default();
        if let Some(id) = item.get("call_id").and_then(Value::as_str) {
            entry.call_id = Some(id.to_string());
        }
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            entry.name = name.to_string();
        }
        if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
            if entry.arguments.is_empty() {
                entry.arguments = arguments.to_string();
            }
        }
    }

    fn complete_item(&mut self, item: &Value, envelope: &Value) -> Option<ToolCall> {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return None;
        }
        let key = item_key(item, envelope);
        if !key.is_empty() && self.emitted.contains(&key) {
            return None;
        }

        let partial = if key.is_empty() {
            PartialCall::default()
        } else {
            self.calls.remove(&key).unwrap_or_default()
        };

        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or(partial.call_id)
            .or_else(|| item.get("id").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| key.clone());

        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or(partial.name);
        if name.is_empty() {
            return None;
        }

        let item_arguments = item.get("arguments").and_then(Value::as_str).unwrap_or("");
        let arguments = if item_arguments.is_empty() {
            partial.arguments
        } else {
            item_arguments.to_string()
        };

        if !key.is_empty() {
            self.emitted.insert(key);
        }

        Some(ToolCall::new(call_id, name, arguments))
    }

    fn take_unemitted(&mut self) -> Vec<StreamEvent> {
        let calls = std::mem::take(&mut self.calls);
        let mut events = Vec::new();
        for (key, partial) in calls {
            if partial.name.is_empty() || self.emitted.contains(&key) {
                continue;
            }
            self.emitted.insert(key.clone());
            events.push(StreamEvent::ToolCall(ToolCall::new(
                partial.call_id.unwrap_or_else(|| key.clone()),
                partial.name,
                partial.arguments,
            )));
        }
        events
    }
}

impl SseAccumulator for ResponsesAccumulator {
    fn push_message(&mut self, event: &str, data: &str) -> anyhow::Result<Vec<StreamEvent>> {
        self.push_event(event, data)
    }
}

fn item_key(item: &Value, envelope: &Value) -> String {
    item.get("id")
        .and_then(Value::as_str)
        .or_else(|| item.get("call_id").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| {
            envelope
                .get("output_index")
                .and_then(Value::as_u64)
                .map(|index| format!("index_{index}"))
        })
        .unwrap_or_default()
}

fn usage_from(usage: &Value) -> Usage {
    Usage {
        input_tokens: usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cached_tokens: usage
            .get("input_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64),
    }
}

fn response_failed_error(value: &Value) -> anyhow::Error {
    let error = value
        .get("response")
        .and_then(|response| response.get("error"))
        .or_else(|| value.get("error"));
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| value.get("message").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string());
    anyhow!(
        "provider response failed: {}",
        crate::provider::redact_credentials(&message)
    )
}

fn top_level_error(value: &Value) -> anyhow::Error {
    let message = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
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
    use crate::config::WireFormat;
    use crate::provider::{ProviderRequest, ToolDefinition};

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "gpt-test".to_string(),
            system: "You are Brokk.".to_string(),
            messages: vec![
                ChatMessage::text(Role::User, "hello"),
                ChatMessage {
                    role: Role::Assistant,
                    content: "Running it.".to_string(),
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

    fn feed_sse(accumulator: &mut ResponsesAccumulator, raw: &str) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        let mut event = String::new();
        for line in raw.lines() {
            if let Some(value) = line.strip_prefix("event:") {
                event = value.trim().to_string();
            } else if let Some(value) = line.strip_prefix("data:") {
                events.extend(
                    accumulator
                        .push_event(&event, value.trim())
                        .expect("fixture event should parse"),
                );
                event.clear();
            }
        }
        events
    }

    #[test]
    fn endpoint_joins_base_and_keeps_explicit_responses_path() {
        assert_eq!(
            responses_endpoint("https://api.openai.com/v1"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            responses_endpoint("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            responses_endpoint("https://api.githubcopilot.com"),
            "https://api.githubcopilot.com/responses"
        );
        assert_eq!(
            responses_endpoint("https://example.com/api/v1/responses"),
            "https://example.com/api/v1/responses"
        );
    }

    #[test]
    fn request_body_maps_history_and_flat_tools() {
        let body = build_request_body("gpt-test", &request());
        let input = body["input"].as_array().unwrap();

        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["instructions"], "You are Brokk.");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);

        assert_eq!(input.len(), 4);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "hello");

        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[1]["content"][0]["text"], "Running it.");

        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_1");
        assert_eq!(input[2]["name"], "bash");
        assert_eq!(input[2]["arguments"], r#"{"command":"ls"}"#);

        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[3]["output"], "file.txt");

        let tool = &body["tools"][0];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["name"], "bash");
        assert_eq!(tool["description"], "Run a command");
        assert_eq!(tool["parameters"]["type"], "object");
    }

    #[test]
    fn request_body_nests_reasoning_effort_only_when_explicit() {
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
                body.get("reasoning")
                    .and_then(|reasoning| reasoning.get("effort"))
                    .and_then(Value::as_str),
                expected,
                "unexpected reasoning body for {effort}"
            );
            assert_eq!(
                body.as_object().unwrap().contains_key("reasoning"),
                expected.is_some(),
                "reasoning object presence for {effort}"
            );
        }
    }

    #[test]
    fn user_images_serialize_as_input_image_items() {
        let mut request = request();
        request.messages = vec![ChatMessage::user_with_images(
            "what is this?",
            vec![crate::provider::ImagePart {
                mime: "image/jpeg".to_string(),
                data_base64: "aGVsbG8=".to_string(),
            }],
        )];

        let body = build_request_body("gpt-test", &request);
        let content = &body["input"][0]["content"];

        assert_eq!(body["input"][0]["role"], "user");
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[0]["text"], "what is this?");
        assert_eq!(content[1]["type"], "input_image");
        assert_eq!(content[1]["image_url"], "data:image/jpeg;base64,aGVsbG8=");
    }

    #[test]
    fn harness_system_note_renders_as_a_non_user_input_item() {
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
        let input = body["input"].as_array().unwrap();
        let last = input.last().unwrap();

        assert_eq!(last["role"], "system");
        assert_eq!(last["content"][0]["type"], "input_text");
        assert_eq!(last["content"][0]["text"], note);
        assert_ne!(last["role"], "user");
        assert_ne!(last["role"], "assistant");
    }

    #[test]
    fn text_only_input_keeps_the_input_text_shape() {
        let body = build_request_body("gpt-test", &request());
        assert_eq!(body["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(body["input"][0]["content"][0]["text"], "hello");
        assert_eq!(body["input"][0]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn request_body_omits_empty_assistant_text_but_keeps_call_order() {
        let mut request = request();
        request.messages = vec![
            ChatMessage::text(Role::User, "go"),
            ChatMessage {
                role: Role::Assistant,
                content: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "call_a".to_string(),
                        name: "bash".to_string(),
                        arguments: "{}".to_string(),
                    },
                    ToolCall {
                        id: "call_b".to_string(),
                        name: "bash".to_string(),
                        arguments: "{}".to_string(),
                    },
                ],
                tool_call_id: None,
                attachments: Vec::new(),
            },
            ChatMessage::tool_result("call_a", "a"),
            ChatMessage::tool_result("call_b", "b"),
        ];

        let body = build_request_body("m", &request);
        let input = body["input"].as_array().unwrap();

        assert_eq!(input.len(), 5);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_a");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_b");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[4]["type"], "function_call_output");
    }

    fn context_messages() -> Vec<ChatMessage> {
        vec![
            ChatMessage::text(Role::System, "[harness] note"),
            ChatMessage::text(Role::User, "hello"),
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
            ChatMessage {
                role: Role::Assistant,
                content: String::new(),
                tool_calls: vec![ToolCall {
                    id: "call_3".to_string(),
                    name: "bash".to_string(),
                    arguments: r#"{"command":"id"}"#.to_string(),
                }],
                tool_call_id: None,
                attachments: Vec::new(),
            },
            ChatMessage::tool_result("call_3", "uid=1"),
        ]
    }

    #[test]
    fn context_codec_round_trips_messages_in_native_responses_shape() {
        let messages = context_messages();
        let encoded = encode_context(&messages);
        let items = encoded["input"].as_array().unwrap();
        assert!(encoded.get("messages").is_none());
        assert!(encoded.get("instructions").is_none());
        assert!(encoded.get("tools").is_none());

        assert_eq!(items[0]["role"], "system");
        assert_eq!(items[0]["content"][0]["type"], "input_text");
        assert_eq!(items[0]["content"][0]["text"], "[harness] note");
        assert_eq!(items[1]["role"], "user");
        assert_eq!(items[1]["content"][0]["type"], "input_text");
        assert_eq!(items[1]["content"][0]["text"], "hello");
        assert_eq!(items[2]["role"], "user");
        assert_eq!(items[2]["content"][1]["type"], "input_image");
        assert_eq!(
            items[2]["content"][1]["image_url"],
            "data:image/png;base64,aGVsbG8="
        );
        assert_eq!(items[3]["role"], "assistant");
        assert_eq!(items[3]["content"][0]["type"], "output_text");
        assert_eq!(items[3]["content"][0]["text"], "checking");
        assert_eq!(items[4]["type"], "function_call");
        assert_eq!(items[4]["call_id"], "call_1");
        assert_eq!(items[5]["type"], "function_call");
        assert_eq!(items[5]["call_id"], "call_2");
        assert_eq!(items[6]["type"], "function_call_output");
        assert_eq!(items[6]["call_id"], "call_1");
        assert_eq!(items[6]["output"], "file.txt");
        assert_eq!(items[7]["type"], "function_call_output");
        assert_eq!(items[7]["call_id"], "call_2");
        assert_eq!(items[8]["type"], "function_call");
        assert_eq!(items[8]["call_id"], "call_3");
        assert_eq!(items[9]["type"], "function_call_output");
        assert_eq!(items[9]["call_id"], "call_3");

        let bytes = serde_json::to_vec(&encoded).unwrap();
        let decoded = decode_context(&bytes).unwrap();
        assert_eq!(decoded, messages);

        // Re-encoding a decoded context is stable and byte-identical.
        let reencoded = encode_context(&decoded);
        assert_eq!(reencoded, encoded);
        let reencoded_bytes = serde_json::to_vec(&reencoded).unwrap();
        assert_eq!(decode_context(&reencoded_bytes).unwrap(), messages);
    }

    #[test]
    fn context_decode_regroups_flat_assistant_calls_and_accepts_message_type() {
        let bytes = br#"{"input":[
            {"type":"message","role":"system","content":[{"type":"input_text","text":"note"}]},
            {"role":"user","content":[{"type":"input_text","text":"go"}]},
            {"role":"assistant","content":[{"type":"output_text","text":"working"}]},
            {"type":"function_call","call_id":"call_a","name":"bash","arguments":"{}"},
            {"type":"function_call","call_id":"call_b","name":"bash","arguments":"{}"},
            {"type":"function_call_output","call_id":"call_a","output":"a"},
            {"type":"function_call_output","call_id":"call_b","output":"b"}
        ]}"#;
        let messages = decode_context(bytes).unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0], ChatMessage::text(Role::System, "note"));
        assert_eq!(messages[1], ChatMessage::text(Role::User, "go"));
        assert_eq!(messages[2].role, Role::Assistant);
        assert_eq!(messages[2].content, "working");
        assert_eq!(
            messages[2]
                .tool_calls
                .iter()
                .map(|call| call.id.as_str())
                .collect::<Vec<_>>(),
            ["call_a", "call_b"]
        );
        assert_eq!(messages[3], ChatMessage::tool_result("call_a", "a"));
        assert_eq!(messages[4], ChatMessage::tool_result("call_b", "b"));
    }

    #[test]
    fn context_decode_rejects_malformed_json_and_invalid_shapes() {
        let cases: &[&[u8]] = &[
            b"not json",
            b"[]",
            b"{}",
            br#"{"messages":[]}"#,
            br#"{"input":{}}"#,
            br#"{"input":["x"]}"#,
            br#"{"input":[{"role":"bogus","content":[{"type":"input_text","text":"x"}]}]}"#,
            br#"{"input":[{"role":"user","content":"x"}]}"#,
            br#"{"input":[{"role":"user","content":[]}]}"#,
            br#"{"input":[{"role":"user","content":[{"type":"output_text","text":"x"}]}]}"#,
            br#"{"input":[{"role":"assistant","content":[{"type":"input_image","image_url":"data:image/png;base64,aGVsbG8="}]}]}"#,
            br#"{"input":[{"role":"user","content":[{"type":"input_text"}]}]}"#,
            br#"{"input":[{"role":"user","content":[{"type":"input_image","image_url":"https://example.com/x.png"}]}]}"#,
            br#"{"input":[{"type":"function_call","call_id":"","name":"bash","arguments":"{}"}]}"#,
            br#"{"input":[{"type":"function_call","call_id":"call_1","arguments":"{}"}]}"#,
            br#"{"input":[{"type":"function_call","call_id":"call_1","name":"bash","arguments":5}]}"#,
            br#"{"input":[{"type":"function_call_output","call_id":"","output":"x"}]}"#,
            br#"{"input":[{"type":"function_call_output","call_id":"call_1"}]}"#,
            br#"{"input":[{"type":"unknown","role":"user"}]}"#,
            br#"{"input":[{"type":"function_call","role":"user","call_id":"call_1","name":"bash","arguments":"{}"}]}"#,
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
    fn responses_provider_advertises_and_uses_the_responses_codec() {
        let env_name = "BROKK_TEST_RESPONSES_CODEC_KEY";
        std::env::set_var(env_name, "test-key");
        let config = ProviderConfig {
            wire_format: WireFormat::Responses,
            api_key_env: env_name.to_string(),
            ..Default::default()
        };
        let provider = ResponsesProvider::new(&config).unwrap();
        assert_eq!(provider.wire_format(), WireFormat::Responses);
        let messages = context_messages();
        let encoded = provider.encode_context(&messages);
        assert!(encoded.get("input").is_some());
        assert!(encoded.get("messages").is_none());
        let bytes = serde_json::to_vec(&encoded).unwrap();
        assert_eq!(provider.decode_context(&bytes).unwrap(), messages);
    }

    #[test]
    fn streams_text_deltas_usage_and_done_from_fixture_sse() {
        let mut accumulator = ResponsesAccumulator::default();
        let events = feed_sse(
            &mut accumulator,
            "event: response.output_text.delta\n\
             data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\
             \n\
             event: response.output_text.delta\n\
             data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\"}\n\
             \n\
             event: response.completed\n\
             data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":34,\"input_tokens_details\":{\"cached_tokens\":5}}}}\n\
             \n",
        );

        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hel".to_string()),
                StreamEvent::TextDelta("lo".to_string()),
                StreamEvent::Usage(Usage {
                    input_tokens: 12,
                    output_tokens: 34,
                    cached_tokens: Some(5),
                }),
                StreamEvent::Done,
            ]
        );
    }

    #[test]
    fn aggregates_multiple_fragmented_function_calls() {
        let mut accumulator = ResponsesAccumulator::default();
        let raw = "event: response.output_item.added\n\
             data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_a\",\"call_id\":\"call_a\",\"name\":\"bash\",\"arguments\":\"\"}}\n\
             \n\
             event: response.output_item.added\n\
             data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_b\",\"call_id\":\"call_b\",\"name\":\"bash\",\"arguments\":\"\"}}\n\
             \n\
             event: response.function_call_arguments.delta\n\
             data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_a\",\"delta\":\"{\\\"command\\\":\"}\n\
             \n\
             event: response.function_call_arguments.delta\n\
             data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_b\",\"delta\":\"{\\\"command\\\":\"}\n\
             \n\
             event: response.function_call_arguments.delta\n\
             data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_a\",\"delta\":\"\\\"ls\\\"}\"}\n\
             \n\
             event: response.function_call_arguments.delta\n\
             data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_b\",\"delta\":\"\\\"pwd\\\"}\"}\n\
             \n\
             event: response.output_item.done\n\
             data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"fc_a\",\"call_id\":\"call_a\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}}\n\
             \n\
             event: response.output_item.done\n\
             data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"id\":\"fc_b\",\"call_id\":\"call_b\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"pwd\\\"}\"}}\n\
             \n";

        let events = feed_sse(&mut accumulator, raw);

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
            ]
        );
    }

    /// A malformed call from the model is normalized before it reaches history,
    /// so a later request can never be rejected for its arguments.
    #[test]
    fn malformed_arguments_are_normalized_before_emitting() {
        let mut accumulator = ResponsesAccumulator::default();
        let malformed = r#"{"command":"ls -la","description":"Lyt"#;
        let chunk = serde_json::json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_a",
                "call_id": "call_a",
                "name": "bash",
                "arguments": malformed,
            },
        });
        let events = accumulator
            .push_event("response.output_item.done", &chunk.to_string())
            .unwrap();

        assert_eq!(
            events,
            vec![StreamEvent::ToolCall(ToolCall::new(
                "call_a", "bash", malformed
            ))]
        );
    }

    #[test]
    fn function_call_done_without_fragmented_arguments_still_emits() {
        let mut accumulator = ResponsesAccumulator::default();
        let events = feed_sse(
            &mut accumulator,
            "event: response.output_item.done\n\
             data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"id\":\"fc_a\",\"call_id\":\"call_a\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"id\\\"}\"}}\n\
             \n",
        );

        assert_eq!(
            events,
            vec![StreamEvent::ToolCall(ToolCall {
                id: "call_a".to_string(),
                name: "bash".to_string(),
                arguments: r#"{"command":"id"}"#.to_string(),
            })]
        );
    }

    #[test]
    fn completed_flushes_calls_that_never_got_a_done_item() {
        let mut accumulator = ResponsesAccumulator::default();
        accumulator
            .push_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_a","call_id":"call_a","name":"bash"}}"#,
            )
            .unwrap();
        accumulator
            .push_event(
                "response.function_call_arguments.delta",
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"{}"}"#,
            )
            .unwrap();

        let events = accumulator
            .push_event(
                "response.completed",
                r#"{"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":2}}}"#,
            )
            .unwrap();

        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall(ToolCall {
                    id: "call_a".to_string(),
                    name: "bash".to_string(),
                    arguments: "{}".to_string(),
                }),
                StreamEvent::Usage(Usage {
                    input_tokens: 1,
                    output_tokens: 2,
                    cached_tokens: None,
                }),
                StreamEvent::Done,
            ]
        );
    }

    #[test]
    fn failed_response_becomes_a_readable_error() {
        let mut accumulator = ResponsesAccumulator::default();
        let error = accumulator
            .push_event(
                "response.failed",
                r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"The model exploded"}}}"#,
            )
            .unwrap_err()
            .to_string();

        assert!(error.contains("The model exploded"), "{error}");
        assert!(error.contains("failed"), "{error}");
    }

    #[test]
    fn top_level_error_event_becomes_a_readable_error() {
        let mut accumulator = ResponsesAccumulator::default();
        let error = accumulator
            .push_event(
                "error",
                r#"{"type":"error","message":"Rate limit exceeded"}"#,
            )
            .unwrap_err()
            .to_string();

        assert!(error.contains("Rate limit exceeded"), "{error}");
    }

    #[test]
    fn failed_response_and_top_level_errors_redact_credentials() {
        let mut accumulator = ResponsesAccumulator::default();
        let failed = accumulator
            .push_event(
                "response.failed",
                r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"upstream rejected Bearer sk-live-SECRET123456"}}}"#,
            )
            .unwrap_err()
            .to_string();
        assert!(failed.contains("upstream rejected"), "{failed}");
        assert!(!failed.contains("SECRET123456"), "{failed}");

        let top = accumulator
            .push_event(
                "error",
                r#"{"type":"error","message":"rate limit exceeded for https://user:pass@example.com/?api_key=topsecret"}"#,
            )
            .unwrap_err()
            .to_string();
        assert!(top.contains("rate limit exceeded"), "{top}");
        assert!(!top.contains("pass@"), "{top}");
        assert!(!top.contains("topsecret"), "{top}");
    }

    #[test]
    fn unknown_and_malformed_events_are_skipped() {
        let mut accumulator = ResponsesAccumulator::default();

        assert!(accumulator
            .push_event("response.in_progress", r#"{"type":"response.in_progress"}"#)
            .unwrap()
            .is_empty());
        assert!(accumulator.push_event("", "not json").unwrap().is_empty());
        assert!(accumulator
            .push_event(
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta"}"#
            )
            .unwrap()
            .is_empty());
        assert_eq!(
            accumulator.finish(),
            vec![StreamEvent::Done],
            "finish still closes the stream"
        );
    }

    #[test]
    fn finish_emits_remaining_calls_and_done_once() {
        let mut accumulator = ResponsesAccumulator::default();
        accumulator
            .push_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_a","call_id":"call_a","name":"bash","arguments":"{}"}}"#,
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

    #[test]
    fn copilot_headers_carry_the_gateway_metadata() {
        let headers = copilot_headers();
        assert!(headers
            .iter()
            .any(|(name, value)| *name == "Copilot-Integration-Id"
                && value == COPILOT_INTEGRATION_ID));
        assert!(headers
            .iter()
            .any(|(name, value)| *name == "Editor-Version" && !value.is_empty()));
        assert!(headers
            .iter()
            .any(|(name, value)| *name == "X-Initiator" && value == "user"));
    }

    #[test]
    fn provider_marks_copilot_presets_by_name() {
        let config = ProviderConfig {
            name: "github-copilot".to_string(),
            wire_format: WireFormat::Responses,
            api_key_env: "GH_TOKEN".to_string(),
            ..Default::default()
        };
        assert!(auth::is_copilot_preset(&config));
    }
}

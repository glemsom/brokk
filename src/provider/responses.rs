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
use futures::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest_eventsource::retry::Never;
use reqwest_eventsource::{Event, RequestBuilderExt};
use serde_json::{json, Value};

use crate::config::ProviderConfig;
use crate::provider::{
    auth, describe_stream_error, ChatMessage, Provider, ProviderRequest, Role, StreamEvent,
    ToolCall, Usage,
};

/// Integration id Copilot's gateway requires. `copilot-developer-cli` is
/// accepted for both OAuth and personal-access tokens.
pub const COPILOT_INTEGRATION_ID: &str = "copilot-developer-cli";

/// Editor identifier sent to Copilot's gateway.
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

        let mut builder = self
            .client
            .post(&self.endpoint)
            .header(AUTHORIZATION, format!("Bearer {}", self.api_key))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "text/event-stream");

        if self.copilot {
            for (name, value) in copilot_headers() {
                builder = builder.header(name, value);
            }
        }

        let mut source = builder
            .json(&body)
            .eventsource()
            .context("failed to start the provider SSE request")?;
        source.set_retry_policy(Box::new(Never));

        let mut accumulator = ResponsesAccumulator::default();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    source.close();
                    return Ok(());
                }
                event = source.next() => {
                    match event {
                        None => break,
                        Some(Ok(Event::Open)) => {}
                        Some(Ok(Event::Message(message))) => {
                            match accumulator.push_event(&message.event, &message.data) {
                                Ok(events) => {
                                    let mut done = false;
                                    for event in events {
                                        done |= matches!(event, StreamEvent::Done);
                                        if tx.send(Ok(event)).await.is_err() {
                                            source.close();
                                            return Ok(());
                                        }
                                    }
                                    if done {
                                        source.close();
                                        return Ok(());
                                    }
                                }
                                Err(error) => {
                                    let _ = tx.send(Err(error)).await;
                                    source.close();
                                    return Ok(());
                                }
                            }
                        }
                        Some(Err(error)) => {
                            let message = describe_stream_error(error).await;
                            let _ = tx.send(Err(anyhow!(message))).await;
                            return Ok(());
                        }
                    }
                }
            }
        }

        // The connection closed without an explicit `response.completed`.
        for event in accumulator.finish() {
            if tx.send(Ok(event)).await.is_err() {
                break;
            }
        }
        Ok(())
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

/// Builds the JSON request body for one Responses call.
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

    body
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
    /// Feeds one SSE event/data pair and returns the events it completes.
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

        Some(ToolCall {
            id: call_id,
            name,
            arguments,
        })
    }

    fn take_unemitted(&mut self) -> Vec<StreamEvent> {
        let calls = std::mem::take(&mut self.calls);
        let mut events = Vec::new();
        for (key, partial) in calls {
            if partial.name.is_empty() || self.emitted.contains(&key) {
                continue;
            }
            self.emitted.insert(key.clone());
            events.push(StreamEvent::ToolCall(ToolCall {
                id: partial.call_id.unwrap_or_else(|| key.clone()),
                name: partial.name,
                arguments: partial.arguments,
            }));
        }
        events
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
    anyhow!("provider response failed: {message}")
}

fn top_level_error(value: &Value) -> anyhow::Error {
    let message = value
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| value.get("message").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string());
    anyhow!("provider error: {message}")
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
        }
    }

    /// Feeds raw `event:` / `data:` SSE framing into an accumulator.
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

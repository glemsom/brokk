//! Provider trait, wire-format adapters, and auth.
//!
//! [`build`] selects an adapter from [`ProviderConfig::wire_format`]: the
//! OpenAI-compatible `chat/completions` adapter or the Responses adapter
//! (including GitHub Copilot).

use std::sync::Arc;

use crate::config::{ProviderConfig, ReasoningEffort, WireFormat};
use crate::session::Session;

pub mod auth;
pub mod chat;
pub mod failure;
pub mod responses;
pub mod retry;
mod sse;

/// The author of a chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    /// The wire-format name of the role.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// A complete tool call emitted by the model.
///
/// `arguments` is always a JSON object: both adapters normalize the
/// model's streamed arguments through
/// [`sanitize_tool_arguments`](crate::provider::sanitize_tool_arguments)
/// before a call is ever stored, so no provider call can be rejected for a
/// non-object `arguments` string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl ToolCall {
    /// Builds a call, normalizing its arguments through
    /// [`sanitize_tool_arguments`].
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: sanitize_tool_arguments(arguments.into()),
        }
    }
}

/// Guarantees that `arguments` parses as a JSON object.
///
/// The chat/completions wire format requires it, and a model that emits a
/// malformed call (an unclosed string, a raw pseudo-XML invocation, a truncated
/// stream) would otherwise poison the stored context and get the provider to
/// reject the whole request on every later turn. Whatever command survives the
/// malformed payload is kept; anything else becomes `{}`, the call stays in
/// history paired with its tool result, and the tool executor reports the
/// invalid arguments back to the model.
pub fn sanitize_tool_arguments(arguments: impl Into<String>) -> String {
    let arguments = arguments.into();
    match serde_json::from_str::<serde_json::Value>(&arguments) {
        Ok(serde_json::Value::Object(_)) => arguments,
        Ok(_) => fallback_arguments(&arguments),
        Err(_) => fallback_arguments(&arguments),
    }
}

/// Best-effort recovery for arguments that do not parse as JSON.
///
/// A malformed call still carries whatever the model managed to emit; keeping
/// it readable in history lets the model see and correct its own mistake,
/// while a payload with no trace of a command becomes `{}`.
fn fallback_arguments(arguments: &str) -> String {
    match recover_command(arguments) {
        // The recovered body is already JSON-escaped, so it is spliced in as-is.
        Some(body) => format!(r#"{{"command":"{body}"}}"#),
        None => "{}".to_string(),
    }
}

/// Extracts the `command` member out of a payload that is not valid JSON.
///
/// Only a string value carries a command, so a nested container or an absent
/// value recovers nothing.
fn recover_command(arguments: &str) -> Option<String> {
    const COMMAND_KEY: &str = r#""command":"#;
    let value = &arguments[arguments.find(COMMAND_KEY)? + COMMAND_KEY.len()..];
    let mut characters = value.chars();
    match characters.next() {
        Some('"') => recover_string_body(&mut characters, true),
        Some('{') | Some('[') => None,
        _ => recover_string_body(&mut characters, false),
    }
}

/// Returns the JSON-escaped body of a string value.
///
/// A truncated payload has no closing quote, so the remainder is the value.
/// `quoted` marks the shape the scanner was entered with: a quoted value ends at
/// its closing quote, while a bare one additionally ends at the comma that
/// introduces the next member and must have its own quotes escaped. Backslash
/// escapes are copied verbatim because the body is already escaped, and control
/// characters become spaces since JSON strings hold them only escaped.
fn recover_string_body(characters: &mut std::str::Chars<'_>, quoted: bool) -> Option<String> {
    let mut body = String::new();
    while let Some(character) = characters.next() {
        match character {
            '"' if quoted => break,
            ',' if !quoted => break,
            '\\' => match characters.next() {
                Some(escaped) => {
                    body.push('\\');
                    body.push(escaped);
                }
                // A cut inside an escape sequence leaves nothing to copy.
                None => break,
            },
            '"' => body.push_str(r#"\""#),
            other if other.is_control() => body.push(' '),
            other => body.push(other),
        }
    }
    let trimmed = body.trim_end();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// One image part attached to a user message.
///
/// The bytes are already base64-encoded so adapters can put them straight into
/// a `data:` URL without re-encoding the history on every provider call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePart {
    pub mime: String,
    pub data_base64: String,
}

impl ImagePart {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data_base64)
    }

    pub fn from_data_url(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("data:")
            .ok_or_else(|| "image URL must be a data: URL".to_string())?;
        let (meta, data) = rest
            .split_once(',')
            .ok_or_else(|| "data URL is missing ','".to_string())?;
        let mime = meta
            .strip_suffix(";base64")
            .ok_or_else(|| "data URL must be base64-encoded".to_string())?;
        if mime.is_empty() {
            return Err("data URL is missing a MIME type".to_string());
        }
        if data.is_empty() {
            return Err("data URL is missing image data".to_string());
        }
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|error| format!("invalid base64 image data: {error}"))?;
        Ok(Self {
            mime: mime.to_string(),
            data_base64: data.to_string(),
        })
    }
}

/// A structural validation failure decoding an editable working context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCodecError {
    message: String,
}

impl ContextCodecError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ContextCodecError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ContextCodecError {}

/// Parses a working-context JSON envelope and extracts its top-level array.
///
/// Shared by the wire-format codecs so envelope validation and error wording
/// stay identical: the JSON must be an object containing a top-level array
/// under `key` (`messages` for Chat, `input` for Responses).
pub(crate) fn decode_context_items(
    bytes: &[u8],
    key: &str,
) -> Result<Vec<serde_json::Value>, ContextCodecError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| ContextCodecError::new(format!("invalid JSON: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| ContextCodecError::new("context must be a JSON object"))?;
    object
        .get(key)
        .and_then(serde_json::Value::as_array)
        .cloned()
        .ok_or_else(|| ContextCodecError::new(format!("context must contain a '{key}' array")))
}

/// One message in the conversation history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    /// Images attached to a user message.
    pub attachments: Vec<ImagePart>,
}

impl ChatMessage {
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            attachments: Vec::new(),
        }
    }

    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
            attachments: Vec::new(),
        }
    }

    pub fn user_with_images(content: impl Into<String>, attachments: Vec<ImagePart>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            attachments,
        }
    }
}

/// Declaration of a tool exposed to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// One request to a provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinition>,
    /// Frozen at turn start; see `docs/architecture.md` for wire mapping.
    pub reasoning_effort: ReasoningEffort,
}

/// Token usage reported by a provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Tokens served from the provider's cache, when reported.
    pub cached_tokens: Option<u64>,
}

/// Which kind of provider call produced reported usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsagePurpose {
    Normal,
    Compaction,
}

/// An event emitted while streaming a response.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    Refusal(String),
    /// A complete tool call, emitted once.
    ToolCall(ToolCall),
    Usage(Usage),
    /// The stream completed normally.
    Done,
}

/// A streaming provider adapter.
#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn context_window(&self) -> usize;
    /// Native wire format spoken by this adapter (identifies its context codec).
    fn wire_format(&self) -> WireFormat {
        WireFormat::Chat
    }
    /// Serializes conversation messages in this adapter's native working-context
    /// schema (no system prompt or tool definitions). Defaults to the Chat wire
    /// format so test providers inherit the same editable-context codec.
    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
        chat::encode_context(messages)
    }
    /// Parses an edited working-context file in this adapter's native schema.
    /// Defaults to the Chat wire format.
    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
        chat::decode_context(bytes)
    }
    async fn stream(
        &self,
        request: ProviderRequest,
        tx: tokio::sync::mpsc::Sender<anyhow::Result<StreamEvent>>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<()>;
}

/// Builds the provider adapter selected by `config.wire_format`.
///
/// The session id is forwarded to adapters that require per-session routing,
/// such as OpenCode Go's `X-Opencode-Session` header.
pub fn build(config: &ProviderConfig, session: &Session) -> anyhow::Result<Arc<dyn Provider>> {
    match config.wire_format {
        WireFormat::Chat => Ok(Arc::new(chat::ChatProvider::new(
            config,
            &session.id().to_string(),
        )?)),
        WireFormat::Responses => Ok(Arc::new(responses::ResponsesProvider::new(config)?)),
    }
}

/// Maximum number of body characters included in a provider error message.
pub(crate) const ERROR_SNIPPET_CHARS: usize = 500;

/// A lower-level SSE transport or framing failure.
pub(crate) enum StreamError {
    InvalidStatusCode(reqwest::StatusCode, reqwest::Response),
    InvalidContentType(reqwest::header::HeaderValue, reqwest::Response),
    Transport(reqwest::Error),
    StreamEnded,
    Other(String),
}

/// Turns a lower-level SSE transport error into a model-facing message.
///
/// Shared by both wire-format adapters so HTTP/error wording never drifts
/// between them; event parsing stays adapter-specific.
pub(crate) async fn describe_stream_error(error: StreamError) -> String {
    match error {
        StreamError::InvalidStatusCode(status, response) => {
            let body = response.text().await.unwrap_or_default();
            format!("provider returned HTTP {status}: {}", snippet(&body))
        }
        StreamError::InvalidContentType(content_type, response) => {
            let body = response.text().await.unwrap_or_default();
            format!(
                "provider returned unexpected content type {content_type:?}: {}",
                snippet(&body)
            )
        }
        StreamError::Transport(error) => format!("provider request failed: {error}"),
        StreamError::StreamEnded => "provider stream ended unexpectedly".to_string(),
        StreamError::Other(error) => format!("provider stream error: {error}"),
    }
}

/// Trims an HTTP error body to a short, single-snippet message.
pub(crate) fn snippet(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return "<empty response body>".to_string();
    }
    let mut snippet: String = trimmed.chars().take(ERROR_SNIPPET_CHARS).collect();
    if trimmed.chars().count() > ERROR_SNIPPET_CHARS {
        snippet.push('…');
    }
    snippet
}

/// Conservative classifier for provider API validation rejections of an edited
/// context. Only message/tool-shape validation failures match; generic HTTP
/// 400/422 errors and context-window overflow errors do not.
pub(crate) fn is_provider_context_rejection(message: &str) -> bool {
    if is_provider_context_overflow(message) {
        return false;
    }
    let lower = message.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "invalid role",
        "unknown role",
        "bad role",
        "role sequence",
        "invalid message",
        "invalid content",
        "invalid tool_call",
        "invalid tool call",
        "invalid type for 'messages",
        "invalid value for 'messages",
        "messages[",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Conservative classifier for provider context-window overflow errors.
/// Ordinary network/server/rate-limit/stream errors are not matched.
pub(crate) fn is_provider_context_overflow(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "context_length_exceeded",
        "context length exceeded",
        "maximum context length",
        "context length",
        "context window",
        "too many tokens",
        "token limit",
        "maximum number of tokens",
        "prompt is too long",
        "input is too long",
        "request too large",
        "reduce the length of the messages",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(wire_format: WireFormat) -> ProviderConfig {
        ProviderConfig {
            name: "test".to_string(),
            wire_format,
            ..Default::default()
        }
    }

    fn session() -> Session {
        let root = tempfile::tempdir().unwrap();
        Session::create_in(root.path()).unwrap()
    }

    #[test]
    fn build_selects_chat_for_chat_wire_format() {
        let env_name = "BROKK_TEST_BUILD_CHAT_KEY";
        std::env::set_var(env_name, "test-key");
        let config = ProviderConfig {
            api_key_env: env_name.to_string(),
            ..config(WireFormat::Chat)
        };

        let result = build(&config, &session());

        std::env::remove_var(env_name);
        assert!(result.is_ok(), "expected a chat provider");
    }

    #[test]
    fn image_part_data_url_round_trips_and_rejects_non_data_urls() {
        let part = ImagePart {
            mime: "image/png".to_string(),
            data_base64: "aGVsbG8=".to_string(),
        };
        assert_eq!(ImagePart::from_data_url(&part.data_url()).unwrap(), part);

        for bad in [
            "https://example.com/x.png",
            "data:image/png,plain",
            "data:;base64,aGVsbG8=",
            "data:image/png;base64,",
            "data:image/png;base64,!!!",
        ] {
            assert!(
                ImagePart::from_data_url(bad).is_err(),
                "should reject {bad:?}"
            );
        }
    }

    #[test]
    fn build_selects_responses_for_responses_wire_format() {
        let env_name = "BROKK_TEST_BUILD_RESPONSES_KEY";
        std::env::set_var(env_name, "test-key");
        let config = ProviderConfig {
            api_key_env: env_name.to_string(),
            ..config(WireFormat::Responses)
        };

        let result = build(&config, &session());

        std::env::remove_var(env_name);
        let provider = result.expect("expected a Responses provider");
        assert_eq!(provider.name(), "test");
    }

    #[test]
    fn sanitize_tool_arguments_passes_valid_objects_through() {
        let arguments = r#"{"command":"ls","description":"List"}"#;
        assert_eq!(sanitize_tool_arguments(arguments), arguments);
        assert_eq!(sanitize_tool_arguments("{}"), "{}");
    }

    #[test]
    fn sanitize_tool_arguments_recovers_a_truncated_command_string() {
        // The model cut the payload after `"description"`: the command survives.
        let truncated = r#"{"command":"cd /tmp\necho ok","description"Lyt"#;
        assert_eq!(
            sanitize_tool_arguments(truncated),
            r#"{"command":"cd /tmp\necho ok"}"#
        );
    }

    #[test]
    fn sanitize_tool_arguments_recovers_a_cut_bare_command_value() {
        let cut = r#"{"command":"ls -la","des"#;
        assert_eq!(sanitize_tool_arguments(cut), r#"{"command":"ls -la"}"#);
    }

    #[test]
    fn sanitize_tool_arguments_replaces_unrecoverable_payloads_with_an_object() {
        for payload in [
            "",
            "   ",
            r#"description>Lyt efter JSON</parameter"#,
            r#"["ls"]"#,
            "null",
            "5",
        ] {
            assert_eq!(sanitize_tool_arguments(payload), "{}", "{payload:?}");
        }
    }

    #[test]
    fn context_rejection_classifier_matches_only_message_validation_failures() {
        for message in [
            "provider error: invalid_request_error: invalid role sequence",
            "provider returned HTTP 400: invalid message: missing role",
            "provider error: invalid tool_call_id",
            "provider returned HTTP 400: messages[1].content: invalid type",
        ] {
            assert!(
                is_provider_context_rejection(message),
                "expected rejection: {message}"
            );
        }
        for message in [
            "provider error: provider returned HTTP 400: bad body",
            "provider returned HTTP 400: invalid_request_error: model does not exist",
            "provider returned HTTP 422: unprocessable entity",
            "provider error: bad request",
            "provider returned HTTP 400: context_length_exceeded",
            "provider error: maximum context length is 200000 tokens",
            "network is down",
            "provider returned HTTP 500: upstream overloaded",
            "provider returned HTTP 429: rate limit exceeded",
            "provider stream error: stream exploded",
        ] {
            assert!(
                !is_provider_context_rejection(message),
                "must not be treated as context rejection: {message}"
            );
        }
    }

    #[test]
    fn context_overflow_classifier_is_conservative() {
        for message in [
            "provider returned HTTP 400: context_length_exceeded",
            "provider error: maximum context length is 200000 tokens",
            "provider error: prompt is too long",
            "provider error: input is too long for this model",
            "provider error: too many tokens requested",
        ] {
            assert!(
                is_provider_context_overflow(message),
                "expected overflow: {message}"
            );
        }
        for message in [
            "network is down",
            "provider returned HTTP 500: upstream overloaded",
            "provider returned HTTP 429: rate limit exceeded",
            "provider error: model exploded",
            "provider stream error: stream exploded",
        ] {
            assert!(
                !is_provider_context_overflow(message),
                "must not be treated as overflow: {message}"
            );
        }
    }
}

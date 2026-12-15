//! Provider trait, wire-format adapters, and auth.
//!
//! [`build`] selects an adapter from [`ProviderConfig::wire_format`]: the
//! OpenAI-compatible `chat/completions` adapter or the Responses adapter
//! (including GitHub Copilot).

use std::sync::Arc;

use crate::config::{ProviderConfig, WireFormat};
use crate::session::Session;

pub mod auth;
pub mod chat;
pub mod responses;

/// The author of a chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// System instructions.
    System,
    /// A user turn.
    User,
    /// An assistant turn.
    Assistant,
    /// The result of a tool call.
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// Provider-assigned call identifier.
    pub id: String,
    /// Name of the tool to invoke.
    pub name: String,
    /// Raw JSON arguments, as sent by the model.
    pub arguments: String,
}

/// One image part attached to a user message.
///
/// The bytes are already base64-encoded so adapters can put them straight into
/// a `data:` URL without re-encoding the history on every provider call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePart {
    /// MIME type, e.g. `image/png`.
    pub mime: String,
    /// Standard base64 encoding of the image bytes.
    pub data_base64: String,
}

impl ImagePart {
    /// Builds a `data:<mime>;base64,<data>` URL.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.data_base64)
    }

    /// Parses a `data:<mime>;base64,<data>` URL into an image part.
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
    /// Creates a codec error with a model-facing reason.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The human/model-facing reason.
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
    /// Message author.
    pub role: Role,
    /// Text content.
    pub content: String,
    /// Tool calls made by an assistant message.
    pub tool_calls: Vec<ToolCall>,
    /// The tool call this message is the result of (tool messages).
    pub tool_call_id: Option<String>,
    /// Images attached to a user message.
    pub attachments: Vec<ImagePart>,
}

impl ChatMessage {
    /// Constructs a plain text message.
    pub fn text(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            attachments: Vec::new(),
        }
    }

    /// Constructs a tool-result message.
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
            attachments: Vec::new(),
        }
    }

    /// Constructs a user message carrying text and image parts.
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
    /// Tool name.
    pub name: String,
    /// Human/model-facing description.
    pub description: String,
    /// JSON Schema for the arguments.
    pub parameters: serde_json::Value,
}

/// One request to a provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRequest {
    /// Model identifier.
    pub model: String,
    /// System instructions, rendered as the first message.
    pub system: String,
    /// Conversation history.
    pub messages: Vec<ChatMessage>,
    /// Tools available for this request.
    pub tools: Vec<ToolDefinition>,
}

/// Token usage reported by a provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Prompt/input tokens.
    pub input_tokens: u64,
    /// Completion/output tokens.
    pub output_tokens: u64,
    /// Tokens served from the provider's cache, when reported.
    pub cached_tokens: Option<u64>,
}

/// Which kind of provider call produced reported usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsagePurpose {
    /// An ordinary task turn.
    Normal,
    /// An isolated context-compaction summarization call.
    Compaction,
}

/// An event emitted while streaming a response.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A fragment of assistant text.
    TextDelta(String),
    /// The provider declined to fulfill the request (refusal/refusal delta).
    Refusal(String),
    /// A complete tool call, emitted once.
    ToolCall(ToolCall),
    /// Token usage for the turn.
    Usage(Usage),
    /// The stream completed normally.
    Done,
}

/// A streaming provider adapter.
#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    /// Human-readable provider name.
    fn name(&self) -> &str;
    /// Context window in tokens.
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
    /// Streams one request, sending events through `tx`.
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

/// Turns a lower-level SSE transport error into a model-facing message.
///
/// Shared by both wire-format adapters so HTTP/error wording never drifts
/// between them; event parsing stays adapter-specific.
pub(crate) async fn describe_stream_error(error: reqwest_eventsource::Error) -> String {
    use reqwest_eventsource::Error as SourceError;

    match error {
        SourceError::InvalidStatusCode(status, response) => {
            let body = response.text().await.unwrap_or_default();
            format!("provider returned HTTP {status}: {}", snippet(&body))
        }
        SourceError::InvalidContentType(content_type, response) => {
            let body = response.text().await.unwrap_or_default();
            format!(
                "provider returned unexpected content type {content_type:?}: {}",
                snippet(&body)
            )
        }
        SourceError::Transport(error) => format!("provider request failed: {error}"),
        SourceError::StreamEnded => "provider stream ended unexpectedly".to_string(),
        other => format!("provider stream error: {other}"),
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

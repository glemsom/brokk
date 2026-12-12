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

/// An event emitted while streaming a response.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A fragment of assistant text.
    TextDelta(String),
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
}

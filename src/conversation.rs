//! Live conversation history and its change counter.
//!
//! Owns the ordered message history the agent loop sends to the provider.
//! Every mutation advances the internal generation so working-context
//! bookkeeping can detect in-memory changes without callers bumping it;
//! reads never change it. Callers cannot mutate the underlying vector.

use crate::provider::{ChatMessage, ImagePart, Role, ToolCall};

/// The live message history shared by the agent loop and working-context
/// bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    messages: Vec<ChatMessage>,
    generation: u64,
}

impl Conversation {
    /// Initializes history from the optional harness-generated initial
    /// context. Construction is the baseline state and does not advance the
    /// change counter.
    pub fn new(initial_context: impl Into<String>) -> Self {
        let initial_context = initial_context.into();
        let mut messages = Vec::new();
        if !initial_context.is_empty() {
            messages.push(ChatMessage::text(Role::User, initial_context));
        }
        Self {
            messages,
            generation: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn from_messages(messages: Vec<ChatMessage>) -> Self {
        Self {
            messages,
            generation: 0,
        }
    }

    /// Number of messages in history.
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Advances on every mutation; read-only operations leave it unchanged.
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Read-only view of the live history.
    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// Cloned snapshot of the live history, for a provider request or bookkeeping.
    pub fn snapshot(&self) -> Vec<ChatMessage> {
        self.messages.clone()
    }

    /// Appends a user message without images.
    pub fn append_user_message(&mut self, content: impl Into<String>) {
        self.messages.push(ChatMessage::text(Role::User, content));
        self.bump();
    }

    /// Appends a user message with its image attachments.
    pub fn append_user_message_with_images(
        &mut self,
        content: impl Into<String>,
        attachments: Vec<ImagePart>,
    ) {
        self.messages
            .push(ChatMessage::user_with_images(content, attachments));
        self.bump();
    }

    /// Appends a harness-owned system note.
    pub fn append_system_note(&mut self, content: impl Into<String>) {
        self.messages.push(ChatMessage::text(Role::System, content));
        self.bump();
    }

    /// Appends the result of one tool call.
    pub fn append_tool_result(&mut self, call_id: impl Into<String>, content: impl Into<String>) {
        self.messages
            .push(ChatMessage::tool_result(call_id, content));
        self.bump();
    }

    /// Commits one assistant segment, optionally carrying the tool calls that
    /// follow it.
    pub fn commit_assistant_segment(
        &mut self,
        content: impl Into<String>,
        tool_calls: Vec<ToolCall>,
    ) {
        self.messages.push(ChatMessage {
            role: Role::Assistant,
            content: content.into(),
            tool_calls,
            tool_call_id: None,
            attachments: Vec::new(),
        });
        self.bump();
    }

    /// Replaces the whole history, e.g. after adopting an edited working
    /// context or compacting. Callers preserve any tail they need from a
    /// snapshot or the `messages` slice before calling.
    pub fn replace_history(&mut self, messages: Vec<ChatMessage>) {
        self.messages = messages;
        self.bump();
    }

    fn bump(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ImagePart, ToolCall};

    fn image(id: &str) -> ImagePart {
        ImagePart {
            mime: "image/png".to_string(),
            data_base64: id.to_string(),
        }
    }

    #[test]
    fn new_without_initial_context_starts_empty_at_generation_zero() {
        let conversation = Conversation::new("");
        assert!(conversation.is_empty());
        assert_eq!(conversation.len(), 0);
        assert_eq!(conversation.generation(), 0);
        assert!(conversation.messages().is_empty());
        assert!(conversation.snapshot().is_empty());
    }

    #[test]
    fn new_seeds_initial_context_as_first_user_message_without_advancing_counter() {
        let conversation = Conversation::new("initial instructions");
        assert_eq!(conversation.len(), 1);
        assert_eq!(conversation.generation(), 0);
        let first = &conversation.messages()[0];
        assert_eq!(first.role, Role::User);
        assert_eq!(first.content, "initial instructions");
        assert!(first.attachments.is_empty());
    }

    #[test]
    fn reads_are_snapshots_or_slices_and_never_advance_the_counter() {
        let mut conversation = Conversation::new("initial");
        conversation.append_user_message("hello");
        let generation = conversation.generation();
        let _ = conversation.messages();
        let _ = conversation.snapshot();
        let _ = conversation.len();
        let _ = conversation.is_empty();
        assert_eq!(conversation.generation(), generation);
    }

    #[test]
    fn append_user_message_adds_a_text_user_message_and_advances_counter() {
        let mut conversation = Conversation::new("initial");
        let before = conversation.generation();
        conversation.append_user_message("hello");
        assert_eq!(conversation.generation(), before + 1);
        let message = conversation.messages().last().unwrap();
        assert_eq!(message.role, Role::User);
        assert_eq!(message.content, "hello");
        assert!(message.tool_calls.is_empty());
        assert!(message.tool_call_id.is_none());
        assert!(message.attachments.is_empty());
    }

    #[test]
    fn append_user_message_with_images_preserves_attachments_and_advances_counter() {
        let mut conversation = Conversation::new("");
        let before = conversation.generation();
        let attachments = vec![image("a"), image("b")];
        conversation.append_user_message_with_images("look", attachments.clone());
        assert_eq!(conversation.generation(), before + 1);
        let message = conversation.messages().last().unwrap();
        assert_eq!(message.role, Role::User);
        assert_eq!(message.content, "look");
        assert_eq!(message.attachments, attachments);
    }

    #[test]
    fn append_system_note_adds_a_system_message_and_advances_counter() {
        let mut conversation = Conversation::new("");
        let before = conversation.generation();
        conversation.append_system_note("[harness] note");
        assert_eq!(conversation.generation(), before + 1);
        let message = conversation.messages().last().unwrap();
        assert_eq!(message.role, Role::System);
        assert_eq!(message.content, "[harness] note");
        assert!(message.attachments.is_empty());
    }

    #[test]
    fn append_tool_result_adds_a_tool_message_and_advances_counter() {
        let mut conversation = Conversation::new("");
        let before = conversation.generation();
        conversation.append_tool_result("call_1", "output");
        assert_eq!(conversation.generation(), before + 1);
        let message = conversation.messages().last().unwrap();
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.content, "output");
        assert_eq!(message.tool_call_id.as_deref(), Some("call_1"));
        assert!(message.tool_calls.is_empty());
        assert!(message.attachments.is_empty());
    }

    #[test]
    fn commit_assistant_segment_stores_text_and_tool_calls_and_advances_counter() {
        let mut conversation = Conversation::new("");
        let before = conversation.generation();
        let calls = vec![ToolCall {
            id: "call_1".to_string(),
            name: "bash".to_string(),
            arguments: "{\"command\":\"ls\"}".to_string(),
        }];
        conversation.commit_assistant_segment("working on it", calls.clone());
        assert_eq!(conversation.generation(), before + 1);
        let message = conversation.messages().last().unwrap();
        assert_eq!(message.role, Role::Assistant);
        assert_eq!(message.content, "working on it");
        assert_eq!(message.tool_calls, calls);
        assert!(message.tool_call_id.is_none());
        assert!(message.attachments.is_empty());
    }

    #[test]
    fn commit_assistant_segment_without_tool_calls_advances_counter() {
        let mut conversation = Conversation::new("");
        let before = conversation.generation();
        conversation.commit_assistant_segment("done", Vec::new());
        assert_eq!(conversation.generation(), before + 1);
        let message = conversation.messages().last().unwrap();
        assert_eq!(message.role, Role::Assistant);
        assert_eq!(message.content, "done");
        assert!(message.tool_calls.is_empty());
    }

    #[test]
    fn replace_history_replaces_all_messages_and_advances_counter() {
        let mut conversation = Conversation::new("initial");
        conversation.append_user_message("hello");
        conversation.append_system_note("[harness] note");
        let before = conversation.generation();

        let replacement = vec![
            ChatMessage::text(Role::System, "summary"),
            ChatMessage::text(Role::User, "kept tail"),
        ];
        conversation.replace_history(replacement.clone());

        assert_eq!(conversation.generation(), before + 1);
        assert_eq!(conversation.snapshot(), replacement);
        assert_eq!(conversation.len(), 2);
    }

    #[test]
    fn generation_advances_once_per_mutation_across_all_operations() {
        let mut conversation = Conversation::new("initial");
        assert_eq!(conversation.generation(), 0);

        conversation.append_user_message("u1");
        assert_eq!(conversation.generation(), 1);

        conversation.append_user_message_with_images("u2", vec![image("a")]);
        assert_eq!(conversation.generation(), 2);

        conversation.append_system_note("s1");
        assert_eq!(conversation.generation(), 3);

        conversation.append_tool_result("call_1", "r1");
        assert_eq!(conversation.generation(), 4);

        conversation.commit_assistant_segment("a1", Vec::new());
        assert_eq!(conversation.generation(), 5);

        conversation.replace_history(vec![ChatMessage::text(Role::User, "fresh")]);
        assert_eq!(conversation.generation(), 6);
    }
}

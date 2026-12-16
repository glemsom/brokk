//! Editable working-context storage and bookkeeping.
//!
//! Owns the session-scoped working file, last-good recovery snapshot, codec
//! identity sidecar, and archive snapshots. The agent loop syncs live history
//! through this module at each turn boundary; see `docs/architecture.md`.

use crate::config::{ProviderConfig, WireFormat};
use crate::meter::HARNESS_PREFIX;
use crate::provider::{ChatMessage, ContextCodecError, Provider, Role};
use crate::session::{Session, TranscriptEvent};

/// The narrow codec seam the working-context module encodes and decodes with.
///
/// Every [`Provider`] satisfies it through its `encode_context` and
/// `decode_context` methods, so wire-format logic stays at the provider
/// boundary while tests can supply a fake codec without streaming support.
pub trait ContextCodec {
    fn name(&self) -> &str;
    fn wire_format(&self) -> WireFormat;
    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value;
    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError>;
}

impl<T: Provider + ?Sized> ContextCodec for T {
    fn name(&self) -> &str {
        Provider::name(self)
    }

    fn wire_format(&self) -> WireFormat {
        Provider::wire_format(self)
    }

    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
        Provider::encode_context(self, messages)
    }

    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
        Provider::decode_context(self, bytes)
    }
}

/// Working-file bytes that differ from the harness's last known hash.
#[derive(Debug)]
pub struct ChangedWorkingFile {
    pub bytes: Vec<u8>,
    /// True when the harness had not yet recorded any working-file hash.
    pub initial_load: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditOutcome {
    Unchanged,
    Adopted,
    Rejected,
    /// Initial load failed to decode; the caller may recover from last-good.
    Corrupted {
        reason: String,
    },
}

/// Bookkeeping that travels with the editable working-context files.
#[derive(Debug)]
pub struct WorkingContext {
    file_hash: Option<u64>,
    saved_len: usize,
    last_good_len: usize,
    edit_pending: bool,
    preserved_tail: Vec<ChatMessage>,
    rejection_retried: bool,
    codec_identity: Option<CodecIdentity>,
    generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CodecIdentity {
    provider: String,
    wire_format: WireFormat,
    model: String,
    base_url: String,
}

impl WorkingContext {
    pub fn new(initial_saved_len: usize) -> Self {
        Self {
            file_hash: None,
            saved_len: initial_saved_len,
            last_good_len: 0,
            edit_pending: false,
            preserved_tail: Vec::new(),
            rejection_retried: false,
            codec_identity: None,
            generation: 0,
        }
    }

    pub fn bump_generation(&mut self) {
        self.generation = self.generation.saturating_add(1);
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn file_hash(&self) -> Option<u64> {
        self.file_hash
    }

    pub fn saved_len(&self) -> usize {
        self.saved_len
    }

    pub fn last_good_len(&self) -> usize {
        self.last_good_len
    }

    pub fn edit_pending(&self) -> bool {
        self.edit_pending
    }

    pub fn rejection_retried(&self) -> bool {
        self.rejection_retried
    }

    pub fn set_rejection_retried(&mut self, retried: bool) {
        self.rejection_retried = retried;
    }

    pub fn take_preserved_tail(&mut self) -> Vec<ChatMessage> {
        std::mem::take(&mut self.preserved_tail)
    }

    pub fn clear_edit_pending(&mut self) {
        self.edit_pending = false;
        self.preserved_tail.clear();
    }

    pub fn mark_edit_adopted(&mut self, preserved_tail: Vec<ChatMessage>) {
        self.edit_pending = true;
        self.preserved_tail = preserved_tail;
        self.rejection_retried = false;
    }

    /// Records a completed provider call. Returns true when it accepted a
    /// pending model edit, which may now advance the last-good snapshot.
    pub fn accept_provider_result(&mut self) -> bool {
        self.rejection_retried = false;
        if self.edit_pending {
            self.edit_pending = false;
            self.preserved_tail.clear();
            true
        } else {
            false
        }
    }

    /// Re-serializes before any edit check can decode a stale-schema file.
    pub fn reserialize_if_codec_changed<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        history: &[ChatMessage],
        codec: &C,
        provider_config: &ProviderConfig,
    ) -> bool {
        let identity = CodecIdentity {
            provider: codec.name().to_string(),
            wire_format: codec.wire_format(),
            model: provider_config.model.clone(),
            base_url: provider_config.base_url.clone(),
        };
        let stored = match self.codec_identity.clone() {
            Some(existing) => Some(existing),
            None => {
                let from_disk = read_codec_identity(&session.context_codec_path());
                if let Some(existing) = &from_disk {
                    self.codec_identity = Some(existing.clone());
                }
                from_disk
            }
        };
        let changed = stored.as_ref() != Some(&identity);
        if changed {
            self.codec_identity = Some(identity.clone());
            write_codec_identity(session, &identity);
            self.sync(session, history, codec);
        }
        changed
    }

    /// Writes the current history to the last-good snapshot without touching
    /// the live working-file hash/length bookkeeping.
    pub fn write_last_good<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        history: &[ChatMessage],
        codec: &C,
    ) {
        let bytes = encode_context_bytes(codec, history);
        match atomic_write(&session.context_last_good_path(), &bytes) {
            Ok(()) => {
                self.last_good_len = history.len();
            }
            Err(error) => {
                tracing::warn!(%error, "failed to write last-good context file");
            }
        }
    }

    /// Unchanged files are never decoded.
    pub fn adopt_edit_if_changed<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        history: &mut Vec<ChatMessage>,
        codec: &C,
        vision: bool,
    ) -> EditOutcome {
        let Some(ChangedWorkingFile {
            bytes,
            initial_load,
        }) = self.read_changed_file(session)
        else {
            return EditOutcome::Unchanged;
        };

        match codec.decode_context(&bytes) {
            Ok(messages) => {
                if !vision
                    && messages
                        .iter()
                        .any(|message| !message.attachments.is_empty())
                {
                    self.reject_edit(
                        session,
                        history,
                        codec,
                        "vision is disabled for this provider; image parts are not allowed",
                    );
                    return EditOutcome::Rejected;
                }
                let loaded = messages.len();
                let saved_len = self.saved_len.min(history.len());
                let tail = history[saved_len..].to_vec();
                let recovery_tail = if self.edit_pending {
                    let mut combined = std::mem::take(&mut self.preserved_tail);
                    combined.extend(tail.iter().cloned());
                    combined
                } else if initial_load {
                    tail.clone()
                } else {
                    let last_good_len = self.last_good_len.min(history.len());
                    history[last_good_len..].to_vec()
                };
                let mut new_history = messages;
                new_history.extend(tail);
                new_history.push(ChatMessage::text(
                    Role::System,
                    format!(
                        "{HARNESS_PREFIX} context edit loaded ({loaded} messages); edited context adopted"
                    ),
                ));
                *history = new_history;
                self.bump_generation();
                self.mark_edit_adopted(recovery_tail);
                session.record_or_warn(&TranscriptEvent::context_edit_loaded(loaded));
                self.sync(session, history, codec);
                EditOutcome::Adopted
            }
            Err(error) => {
                let reason = error.message().to_string();
                if initial_load {
                    return EditOutcome::Corrupted { reason };
                }
                self.reject_edit(session, history, codec, &reason);
                EditOutcome::Rejected
            }
        }
    }

    /// Rewrites the working file so the rejected edit is not re-read.
    pub fn reject_edit<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        history: &mut Vec<ChatMessage>,
        codec: &C,
        reason: &str,
    ) {
        history.push(ChatMessage::text(
            Role::System,
            format!("{HARNESS_PREFIX} context edit rejected: {reason}; previous context kept"),
        ));
        self.bump_generation();
        session.record_or_warn(&TranscriptEvent::context_edit_rejected(reason));
        self.sync(session, history, codec);
    }

    /// Unchanged or unreadable files are a no-op.
    pub fn read_changed_file(&self, session: &Session) -> Option<ChangedWorkingFile> {
        let bytes = match std::fs::read(session.context_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!(%error, "failed to read editable context file");
                return None;
            }
        };
        let hash = hash_bytes(&bytes);
        if self.file_hash == Some(hash) {
            return None;
        }
        Some(ChangedWorkingFile {
            bytes,
            initial_load: self.file_hash.is_none(),
        })
    }

    /// Last-good is not advanced while an unverified model edit is pending.
    pub fn sync<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        history: &[ChatMessage],
        codec: &C,
    ) {
        let bytes = encode_context_bytes(codec, history);
        let hash = hash_bytes(&bytes);
        match atomic_write(&session.context_path(), &bytes) {
            Ok(()) => {
                self.file_hash = Some(hash);
                self.saved_len = history.len();
            }
            Err(error) => {
                tracing::warn!(%error, "failed to write editable context file");
                return;
            }
        }
        if !self.edit_pending {
            match atomic_write(&session.context_last_good_path(), &bytes) {
                Ok(()) => {
                    self.last_good_len = history.len();
                }
                Err(error) => {
                    tracing::warn!(%error, "failed to write last-good context file");
                }
            }
        }
    }
}

pub fn working_file_hash(session: &Session) -> Option<u64> {
    std::fs::read(session.context_path())
        .ok()
        .map(|bytes| hash_bytes(&bytes))
}

pub fn read_last_good_file(session: &Session) -> std::io::Result<Vec<u8>> {
    std::fs::read(session.context_last_good_path())
}

pub fn write_archive<C: ContextCodec + ?Sized>(
    session: &Session,
    history: &[ChatMessage],
    codec: &C,
) -> std::io::Result<std::path::PathBuf> {
    let archive_id = uuid::Uuid::now_v7().to_string();
    let path = session.context_archive_path(&archive_id);
    let bytes = encode_context_bytes(codec, history);
    atomic_write(&path, &bytes)?;
    Ok(path)
}

pub fn remove_archive(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

fn read_codec_identity(path: &std::path::Path) -> Option<CodecIdentity> {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<CodecIdentity>(&bytes) {
            Ok(identity) => Some(identity),
            Err(error) => {
                tracing::warn!(%error, "malformed context codec metadata; treating as stale");
                None
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(%error, "failed to read context codec metadata");
            None
        }
    }
}

fn write_codec_identity(session: &Session, identity: &CodecIdentity) {
    let mut bytes = match serde_json::to_vec_pretty(identity) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, "failed to serialize context codec metadata");
            return;
        }
    };
    bytes.push(b'\n');
    if let Err(error) = atomic_write(&session.context_codec_path(), &bytes) {
        tracing::warn!(%error, "failed to write context codec metadata");
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// Writes `bytes` to `path` via a sibling temp file and atomic rename.
fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("context");
    let temp = parent.join(format!(".{name}.tmp-{}", uuid::Uuid::now_v7()));
    let result = (|| {
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

fn encode_context_bytes<C: ContextCodec + ?Sized>(codec: &C, history: &[ChatMessage]) -> Vec<u8> {
    let value = codec.encode_context(history);
    let fallback = match codec.wire_format() {
        WireFormat::Chat => br#"{"messages":[]}"#.as_slice(),
        WireFormat::Responses => br#"{"input":[]}"#.as_slice(),
    };
    let mut bytes = serde_json::to_vec_pretty(&value).unwrap_or_else(|_| fallback.to_vec());
    bytes.push(b'\n');
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Role;

    struct FakeCodec {
        name: &'static str,
        wire_format: WireFormat,
        envelope: &'static str,
    }

    impl FakeCodec {
        fn chat() -> Self {
            Self {
                name: "fake-chat",
                wire_format: WireFormat::Chat,
                envelope: "messages",
            }
        }

        fn responses() -> Self {
            Self {
                name: "fake-responses",
                wire_format: WireFormat::Responses,
                envelope: "input",
            }
        }
    }

    impl ContextCodec for FakeCodec {
        fn name(&self) -> &str {
            self.name
        }

        fn wire_format(&self) -> WireFormat {
            self.wire_format
        }

        fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
            let items = messages
                .iter()
                .map(|message| {
                    let content = if message.attachments.is_empty() {
                        serde_json::Value::String(message.content.clone())
                    } else {
                        serde_json::json!({
                            "text": message.content,
                            "images": message.attachments.iter().map(|image| serde_json::json!({
                                "mime": image.mime,
                                "data_base64": image.data_base64,
                            })).collect::<Vec<_>>(),
                        })
                    };
                    serde_json::json!({
                        "role": message.role.as_str(),
                        "content": content,
                    })
                })
                .collect::<Vec<_>>();
            serde_json::json!({ self.envelope: items })
        }

        fn decode_context(
            &self,
            bytes: &[u8],
        ) -> Result<Vec<ChatMessage>, crate::provider::ContextCodecError> {
            let value: serde_json::Value = serde_json::from_slice(bytes)
                .map_err(|error| ContextCodecError::new(format!("invalid JSON: {error}")))?;
            let items = value
                .get(self.envelope)
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    ContextCodecError::new(format!(
                        "context must contain a '{}' array",
                        self.envelope
                    ))
                })?;
            items
                .iter()
                .map(|item| {
                    let role = match item["role"].as_str() {
                        Some("system") => Role::System,
                        Some("user") => Role::User,
                        Some("assistant") => Role::Assistant,
                        Some("tool") => Role::Tool,
                        _ => return Err(ContextCodecError::new("invalid role")),
                    };
                    let (content, attachments) = match &item["content"] {
                        serde_json::Value::String(text) => (text.clone(), Vec::new()),
                        serde_json::Value::Object(object) => {
                            let text = object["text"]
                                .as_str()
                                .ok_or_else(|| ContextCodecError::new("invalid content"))?
                                .to_string();
                            let images = object["images"]
                                .as_array()
                                .ok_or_else(|| ContextCodecError::new("invalid images"))?;
                            let attachments = images
                                .iter()
                                .map(|image| {
                                    let mime = image["mime"]
                                        .as_str()
                                        .ok_or_else(|| ContextCodecError::new("invalid mime"))?;
                                    let data_base64 = image["data_base64"]
                                        .as_str()
                                        .ok_or_else(|| ContextCodecError::new("invalid image"))?;
                                    Ok(crate::provider::ImagePart {
                                        mime: mime.to_string(),
                                        data_base64: data_base64.to_string(),
                                    })
                                })
                                .collect::<Result<Vec<_>, ContextCodecError>>()?;
                            (text, attachments)
                        }
                        _ => return Err(ContextCodecError::new("invalid content")),
                    };
                    Ok(ChatMessage {
                        role,
                        content,
                        tool_calls: Vec::new(),
                        tool_call_id: None,
                        attachments,
                    })
                })
                .collect()
        }
    }

    struct PanickingDecodeCodec(FakeCodec);

    impl ContextCodec for PanickingDecodeCodec {
        fn name(&self) -> &str {
            self.0.name()
        }

        fn wire_format(&self) -> WireFormat {
            self.0.wire_format()
        }

        fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
            self.0.encode_context(messages)
        }

        fn decode_context(
            &self,
            _bytes: &[u8],
        ) -> Result<Vec<ChatMessage>, crate::provider::ContextCodecError> {
            panic!("unchanged working file must not be decoded");
        }
    }

    #[test]
    fn adopted_edit_preserves_items_appended_since_the_last_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let synced = vec![
            ChatMessage::text(Role::User, "old"),
            ChatMessage::text(Role::Assistant, "old reply"),
        ];
        let mut context = WorkingContext::new(0);
        context.sync(&session, &synced, &codec);

        let curated = vec![ChatMessage::text(Role::User, "curated")];
        std::fs::write(
            session.context_path(),
            serde_json::to_vec(&codec.encode_context(&curated)).unwrap(),
        )
        .unwrap();

        let mut history = synced;
        history.push(ChatMessage::text(Role::User, "current prompt"));
        history.push(ChatMessage::text(Role::Tool, "tool result"));
        let outcome = context.adopt_edit_if_changed(&session, &mut history, &codec, true);

        assert_eq!(outcome, EditOutcome::Adopted);
        assert_eq!(history[0].content, "curated");
        assert_eq!(history[1].content, "current prompt");
        assert_eq!(history[2].content, "tool result");
        assert_eq!(history[3].role, Role::System);
        assert!(history[3].content.contains("context edit loaded"));
    }

    #[test]
    fn valid_edit_replaces_history_and_records_adoption() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let before = vec![ChatMessage::text(Role::User, "before")];
        let mut context = WorkingContext::new(0);
        context.sync(&session, &before, &codec);

        let curated = vec![
            ChatMessage::text(Role::User, "curated question"),
            ChatMessage::text(Role::Assistant, "curated answer"),
        ];
        std::fs::write(
            session.context_path(),
            serde_json::to_vec(&codec.encode_context(&curated)).unwrap(),
        )
        .unwrap();

        let mut history = before.clone();
        let outcome = context.adopt_edit_if_changed(&session, &mut history, &codec, true);

        assert_eq!(outcome, EditOutcome::Adopted);
        assert_eq!(history[0], curated[0]);
        assert_eq!(history[1], curated[1]);
        assert_eq!(history.len(), 3);
        assert_eq!(history[2].role, Role::System);
        assert_eq!(
            history[2].content,
            "[harness] context edit loaded (2 messages); edited context adopted"
        );
        assert_eq!(context.generation(), 1);
        assert_eq!(
            codec
                .decode_context(&std::fs::read(session.context_path()).unwrap())
                .unwrap(),
            history
        );
        let transcript = std::fs::read_to_string(session.transcript_path()).unwrap();
        assert!(
            transcript.contains("\"type\":\"context_edit_loaded\""),
            "{transcript}"
        );
        assert!(transcript.contains("\"messages\":2"), "{transcript}");
    }

    #[test]
    fn edit_inserting_and_removing_an_image_round_trips_through_the_codec() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let before = vec![ChatMessage::text(Role::User, "before")];
        let mut context = WorkingContext::new(0);
        context.sync(&session, &before, &codec);
        let image = crate::provider::ImagePart {
            mime: "image/png".to_string(),
            data_base64: "aGVsbG8=".to_string(),
        };
        let with_image = vec![ChatMessage::user_with_images("look", vec![image.clone()])];
        std::fs::write(
            session.context_path(),
            serde_json::to_vec(&codec.encode_context(&with_image)).unwrap(),
        )
        .unwrap();

        let mut history = before.clone();
        assert_eq!(
            context.adopt_edit_if_changed(&session, &mut history, &codec, true),
            EditOutcome::Adopted
        );
        let adopted = history
            .iter()
            .find(|message| message.content == "look")
            .expect("edited message adopted");
        assert_eq!(adopted.attachments, vec![image]);
        assert!(
            String::from_utf8_lossy(&std::fs::read(session.context_path()).unwrap())
                .contains("aGVsbG8=")
        );

        let without_image = vec![ChatMessage::text(Role::User, "look")];
        std::fs::write(
            session.context_path(),
            serde_json::to_vec(&codec.encode_context(&without_image)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            context.adopt_edit_if_changed(&session, &mut history, &codec, true),
            EditOutcome::Adopted
        );
        let kept = history
            .iter()
            .find(|message| message.content == "look")
            .expect("edited text kept");
        assert!(kept.attachments.is_empty());
        let working = codec
            .decode_context(&std::fs::read(session.context_path()).unwrap())
            .unwrap();
        assert!(working.iter().all(|message| message.attachments.is_empty()));
        let transcript = std::fs::read_to_string(session.transcript_path()).unwrap();
        assert_eq!(
            transcript
                .lines()
                .filter(|line| line.contains("\"type\":\"context_edit_loaded\""))
                .count(),
            2
        );
    }

    #[test]
    fn edit_inserting_an_image_is_rejected_when_vision_is_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let before = vec![ChatMessage::text(Role::User, "before")];
        let mut context = WorkingContext::new(0);
        context.sync(&session, &before, &codec);
        let with_image = vec![ChatMessage::user_with_images(
            "look",
            vec![crate::provider::ImagePart {
                mime: "image/png".to_string(),
                data_base64: "aGVsbG8=".to_string(),
            }],
        )];
        std::fs::write(
            session.context_path(),
            serde_json::to_vec(&codec.encode_context(&with_image)).unwrap(),
        )
        .unwrap();

        let mut history = before.clone();
        let outcome = context.adopt_edit_if_changed(&session, &mut history, &codec, false);

        assert_eq!(outcome, EditOutcome::Rejected);
        assert_eq!(history[0], before[0]);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].role, Role::System);
        assert!(history[1].content.contains("context edit rejected"));
        assert!(history[1].content.contains("vision"));
        assert!(history.iter().all(|message| message.attachments.is_empty()));
        let transcript = std::fs::read_to_string(session.transcript_path()).unwrap();
        assert!(transcript.contains("\"type\":\"context_edit_rejected\""));
        assert!(!transcript.contains("\"type\":\"context_edit_loaded\""));
        let working = std::fs::read(session.context_path()).unwrap();
        assert!(!String::from_utf8_lossy(&working).contains("aGVsbG8="));
        assert_eq!(
            codec.decode_context(&working).unwrap(),
            history,
            "working file restored so the edit is not re-read"
        );
        assert_eq!(
            context.adopt_edit_if_changed(&session, &mut history, &codec, false),
            EditOutcome::Unchanged
        );
    }

    #[test]
    fn malformed_edit_is_rejected_with_reason_note_and_working_file_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let before = vec![
            ChatMessage::text(Role::User, "before"),
            ChatMessage::text(Role::Assistant, "reply"),
        ];
        let mut context = WorkingContext::new(0);
        context.sync(&session, &before, &codec);
        std::fs::write(session.context_path(), "not json").unwrap();

        let mut history = before.clone();
        let outcome = context.adopt_edit_if_changed(&session, &mut history, &codec, true);

        assert_eq!(outcome, EditOutcome::Rejected);
        assert_eq!(history[0], before[0]);
        assert_eq!(history[1], before[1]);
        assert_eq!(history.len(), 3);
        assert_eq!(history[2].role, Role::System);
        assert!(history[2]
            .content
            .starts_with("[harness] context edit rejected:"));
        assert!(history[2].content.contains("previous context kept"));
        let transcript = std::fs::read_to_string(session.transcript_path()).unwrap();
        assert!(
            transcript.contains("\"type\":\"context_edit_rejected\""),
            "{transcript}"
        );
        assert!(!transcript.contains("\"type\":\"context_edit_loaded\""));
        assert_eq!(
            codec
                .decode_context(&std::fs::read(session.context_path()).unwrap())
                .unwrap(),
            history,
            "working file restored so the bad edit is not re-read"
        );
        assert_eq!(
            context.adopt_edit_if_changed(&session, &mut history, &codec, true),
            EditOutcome::Unchanged
        );
    }

    #[test]
    fn unchanged_working_file_does_not_decode() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = PanickingDecodeCodec(FakeCodec::chat());
        let history_before = vec![ChatMessage::text(Role::User, "hello")];
        let mut context = WorkingContext::new(0);
        context.sync(&session, &history_before, &codec);

        let mut history = history_before;
        let outcome = context.adopt_edit_if_changed(&session, &mut history, &codec, true);

        assert_eq!(outcome, EditOutcome::Unchanged);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content, "hello");
    }

    #[test]
    fn archive_snapshot_is_written_and_removed_by_the_module() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let history = vec![ChatMessage::text(Role::User, "archive me")];

        let path = write_archive(&session, &history, &codec).unwrap();

        assert_eq!(path.parent(), Some(session.dir()));
        assert_eq!(
            codec
                .decode_context(&std::fs::read(&path).unwrap())
                .unwrap(),
            history
        );
        remove_archive(&path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn sync_failure_is_non_fatal_and_leaves_bookkeeping_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        std::fs::remove_dir_all(session.dir()).unwrap();
        let codec = FakeCodec::chat();
        let history = vec![ChatMessage::text(Role::User, "hello")];
        let mut context = WorkingContext::new(0);

        context.sync(&session, &history, &codec);

        assert!(context.file_hash().is_none());
        assert_eq!(context.saved_len(), 0);
        assert_eq!(context.last_good_len(), 0);
    }

    #[test]
    fn codec_switch_reserializes_working_file_and_updates_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let chat = FakeCodec::chat();
        let responses = FakeCodec::responses();
        let history = vec![ChatMessage::text(Role::User, "hello")];
        let chat_config = crate::config::ProviderConfig {
            model: "model".to_string(),
            wire_format: WireFormat::Chat,
            ..Default::default()
        };
        let responses_config = crate::config::ProviderConfig {
            model: "model".to_string(),
            wire_format: WireFormat::Responses,
            ..Default::default()
        };
        let mut context = WorkingContext::new(0);
        assert!(context.reserialize_if_codec_changed(&session, &history, &chat, &chat_config));
        assert!(!context.reserialize_if_codec_changed(&session, &history, &chat, &chat_config));

        // A stale edit in the old schema waits in the working file.
        std::fs::write(
            session.context_path(),
            r#"{"input":[{"role":"user","content":"stale"}]}"#,
        )
        .unwrap();

        let mut resumed = WorkingContext::new(0);
        assert!(resumed.reserialize_if_codec_changed(
            &session,
            &history,
            &responses,
            &responses_config
        ));
        let bytes = std::fs::read(session.context_path()).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(value.get("input").is_some());
        assert!(value.get("messages").is_none());
        assert_eq!(responses.decode_context(&bytes).unwrap(), history);
        assert!(resumed.read_changed_file(&session).is_none());
        let sidecar: serde_json::Value =
            serde_json::from_slice(&std::fs::read(session.context_codec_path()).unwrap()).unwrap();
        assert_eq!(sidecar["wire_format"], "responses");
        assert!(!resumed.reserialize_if_codec_changed(
            &session,
            &history,
            &responses,
            &responses_config
        ));
    }

    #[test]
    fn last_good_snapshot_advances_only_without_pending_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let before = vec![ChatMessage::text(Role::User, "before")];
        let mut context = WorkingContext::new(0);
        context.sync(&session, &before, &codec);

        let edited = vec![ChatMessage::text(Role::User, "edited")];
        context.bump_generation();
        context.mark_edit_adopted(Vec::new());
        context.sync(&session, &edited, &codec);
        assert_eq!(
            codec
                .decode_context(&std::fs::read(session.context_path()).unwrap())
                .unwrap(),
            edited
        );
        assert_eq!(
            codec
                .decode_context(&std::fs::read(session.context_last_good_path()).unwrap())
                .unwrap(),
            before
        );

        assert!(context.accept_provider_result());
        context.write_last_good(&session, &edited, &codec);
        assert_eq!(context.last_good_len(), 1);
        assert_eq!(
            codec
                .decode_context(&std::fs::read(session.context_last_good_path()).unwrap())
                .unwrap(),
            edited
        );
        assert!(!context.accept_provider_result());
    }

    #[test]
    fn changed_file_detection_skips_unchanged_bytes_and_returns_changed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let history = vec![ChatMessage::text(Role::User, "hello")];
        let mut context = WorkingContext::new(0);
        context.sync(&session, &history, &codec);

        assert!(context.read_changed_file(&session).is_none());

        let edited = codec.encode_context(&[ChatMessage::text(Role::User, "curated")]);
        std::fs::write(session.context_path(), serde_json::to_vec(&edited).unwrap()).unwrap();
        let changed = context.read_changed_file(&session).expect("changed file");
        assert!(!changed.initial_load);
        let curated = codec.decode_context(&changed.bytes).unwrap();
        assert_eq!(curated[0].content, "curated");

        context.sync(&session, &curated, &codec);
        assert!(context.read_changed_file(&session).is_none());
        assert_eq!(context.saved_len(), 1);
        assert_eq!(context.last_good_len(), 1);

        let fresh = WorkingContext::new(0);
        let initial = fresh
            .read_changed_file(&session)
            .expect("initial file load");
        assert!(initial.initial_load);
    }

    #[test]
    fn initial_sync_writes_working_file_and_last_good_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = FakeCodec::chat();
        let history = vec![ChatMessage::text(Role::User, "hello")];
        let mut context = WorkingContext::new(0);

        context.sync(&session, &history, &codec);

        assert_eq!(context.saved_len(), 1);
        assert_eq!(context.last_good_len(), 1);
        assert!(context.file_hash().is_some());
        let working = std::fs::read(session.context_path()).unwrap();
        assert_eq!(codec.decode_context(&working).unwrap(), history);
        let last_good = std::fs::read(session.context_last_good_path()).unwrap();
        assert_eq!(codec.decode_context(&last_good).unwrap(), history);
    }
}

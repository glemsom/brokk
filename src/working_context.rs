//! Editable working-context storage and bookkeeping.
//!
//! Owns the session-scoped working file, last-good recovery snapshot, codec
//! identity sidecar, and archive snapshots. The agent loop syncs live history
//! through this module at each turn boundary; see `docs/architecture.md`.

use crate::config::{ProviderConfig, WireFormat};
use crate::provider::{ChatMessage, ContextCodecError, Provider};
use crate::session::Session;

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
                    serde_json::json!({
                        "role": message.role.as_str(),
                        "content": message.content,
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
                    let content = item["content"]
                        .as_str()
                        .ok_or_else(|| ContextCodecError::new("invalid content"))?;
                    Ok(ChatMessage::text(role, content))
                })
                .collect()
        }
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

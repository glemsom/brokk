//! Provider/wire-format codec identity sidecar and working-file reserialization.

use crate::config::{ProviderConfig, WireFormat};
use crate::provider::ChatMessage;
use crate::session::Session;
use crate::working_context::{atomic_write, encode_context_bytes, hash_bytes, ContextCodec};

/// Bookkeeping from one working-file reserialization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResyncOutcome {
    /// Hash of the freshly written working file, or `None` when the write failed.
    pub working_hash: Option<u64>,
    pub history_len: usize,
    pub advanced_last_good: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CodecIdentity {
    provider: String,
    wire_format: WireFormat,
    model: String,
    base_url: String,
}

/// Tracks the provider identity that last wrote the working file.
#[derive(Debug, Default)]
pub struct CodecIdentityStore {
    identity: Option<CodecIdentity>,
}

impl CodecIdentityStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Re-serializes `history` into `codec`'s native schema and updates the
    /// codec sidecar when the active provider identity (provider name, wire
    /// format, model, base URL) differs from the cached or on-disk identity.
    pub fn reserialize_if_changed<C: ContextCodec + ?Sized>(
        &mut self,
        session: &Session,
        codec: &C,
        provider_config: &ProviderConfig,
        history: &[ChatMessage],
        advance_last_good: bool,
    ) -> Option<ResyncOutcome> {
        let identity = CodecIdentity {
            provider: codec.name().to_string(),
            wire_format: codec.wire_format(),
            model: provider_config.model.clone(),
            base_url: provider_config.base_url.clone(),
        };
        let stored = match self.identity.clone() {
            Some(existing) => Some(existing),
            None => {
                let from_disk = read_codec_identity(&session.context_codec_path());
                if let Some(existing) = &from_disk {
                    self.identity = Some(existing.clone());
                }
                from_disk
            }
        };
        if stored.as_ref() == Some(&identity) {
            return None;
        }
        self.identity = Some(identity.clone());
        write_codec_identity(session, &identity);

        let bytes = encode_context_bytes(codec, history);
        let history_len = history.len();
        match atomic_write(&session.context_path(), &bytes) {
            Ok(()) => {
                let working_hash = hash_bytes(&bytes);
                let advanced_last_good = if advance_last_good {
                    match atomic_write(&session.context_last_good_path(), &bytes) {
                        Ok(()) => true,
                        Err(error) => {
                            tracing::warn!(%error, "failed to write last-good context file");
                            false
                        }
                    }
                } else {
                    false
                };
                Some(ResyncOutcome {
                    working_hash: Some(working_hash),
                    history_len,
                    advanced_last_good,
                })
            }
            Err(error) => {
                tracing::warn!(%error, "failed to write editable context file");
                Some(ResyncOutcome {
                    working_hash: None,
                    history_len,
                    advanced_last_good: false,
                })
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::WireFormat;
    use crate::provider::{chat, responses, ContextCodecError, Role};
    use std::path::Path;

    struct NativeCodec {
        name: &'static str,
        wire_format: WireFormat,
    }

    impl NativeCodec {
        fn chat() -> Self {
            Self {
                name: "native-chat",
                wire_format: WireFormat::Chat,
            }
        }

        fn responses() -> Self {
            Self {
                name: "native-responses",
                wire_format: WireFormat::Responses,
            }
        }
    }

    impl ContextCodec for NativeCodec {
        fn name(&self) -> &str {
            self.name
        }

        fn wire_format(&self) -> WireFormat {
            self.wire_format
        }

        fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
            match self.wire_format {
                WireFormat::Chat => chat::encode_context(messages),
                WireFormat::Responses => responses::encode_context(messages),
            }
        }

        fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
            match self.wire_format {
                WireFormat::Chat => chat::decode_context(bytes),
                WireFormat::Responses => responses::decode_context(bytes),
            }
        }
    }

    fn config(wire_format: WireFormat, model: &str) -> ProviderConfig {
        ProviderConfig {
            model: model.to_string(),
            wire_format,
            ..Default::default()
        }
    }

    fn sidecar(session: &Session) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(session.context_codec_path()).unwrap()).unwrap()
    }

    fn decode_file(path: &Path, codec: &NativeCodec) -> Vec<ChatMessage> {
        codec.decode_context(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn first_use_writes_sidecar_and_reserializes_working_file_and_last_good() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = NativeCodec::chat();
        let chat_config = config(WireFormat::Chat, "model-a");
        let history = vec![ChatMessage::text(Role::User, "hello")];
        let mut store = CodecIdentityStore::new();

        let outcome = store
            .reserialize_if_changed(&session, &codec, &chat_config, &history, true)
            .expect("first write changes identity");

        assert_eq!(
            outcome,
            ResyncOutcome {
                working_hash: Some(crate::working_context::hash_bytes(
                    &std::fs::read(session.context_path()).unwrap()
                )),
                history_len: 1,
                advanced_last_good: true,
            }
        );
        assert_eq!(decode_file(&session.context_path(), &codec), history);
        assert_eq!(
            decode_file(&session.context_last_good_path(), &codec),
            history
        );
        let sidecar = sidecar(&session);
        assert_eq!(sidecar["provider"], codec.name());
        assert_eq!(sidecar["wire_format"], "chat");
        assert_eq!(sidecar["model"], "model-a");
        assert_eq!(sidecar["base_url"], chat_config.base_url);
    }

    #[test]
    fn unchanged_identity_does_not_rewrite_working_file() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = NativeCodec::chat();
        let chat_config = config(WireFormat::Chat, "model-a");
        let history = vec![ChatMessage::text(Role::User, "hello")];
        let mut store = CodecIdentityStore::new();
        store
            .reserialize_if_changed(&session, &codec, &chat_config, &history, true)
            .unwrap();

        std::fs::write(session.context_path(), b"stale edit").unwrap();
        assert!(store
            .reserialize_if_changed(&session, &codec, &chat_config, &history, true)
            .is_none());
        assert_eq!(
            std::fs::read(session.context_path()).unwrap(),
            b"stale edit"
        );
    }

    #[test]
    fn fresh_store_reads_sidecar_from_disk_after_crash_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let chat = NativeCodec::chat();
        let responses = NativeCodec::responses();
        let chat_config = config(WireFormat::Chat, "model-a");
        let responses_config = config(WireFormat::Responses, "model-a");
        let history = vec![ChatMessage::text(Role::User, "hello")];
        let mut original = CodecIdentityStore::new();
        original
            .reserialize_if_changed(&session, &chat, &chat_config, &history, true)
            .unwrap();

        let mut resumed = CodecIdentityStore::new();
        assert!(resumed
            .reserialize_if_changed(&session, &chat, &chat_config, &history, true)
            .is_none());

        std::fs::write(
            session.context_path(),
            br#"{"messages":[{"role":"user","content":"stale chat edit"}]}"#,
        )
        .unwrap();
        let mut resumed_new_codec = CodecIdentityStore::new();
        let outcome = resumed_new_codec
            .reserialize_if_changed(&session, &responses, &responses_config, &history, true)
            .expect("wire format switch rewrites the stale working file");
        assert_eq!(outcome.history_len, 1);
        assert!(outcome.working_hash.is_some());
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(session.context_path()).unwrap()).unwrap();
        assert!(value.get("input").is_some());
        assert!(value.get("messages").is_none());
        assert_eq!(decode_file(&session.context_path(), &responses), history);
        assert_eq!(sidecar(&session)["wire_format"], "responses");
        assert!(resumed_new_codec
            .reserialize_if_changed(&session, &responses, &responses_config, &history, true)
            .is_none());
    }

    #[test]
    fn model_change_reserializes_while_pending_edit_keeps_last_good_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = NativeCodec::chat();
        let first_config = config(WireFormat::Chat, "model-a");
        let second_config = config(WireFormat::Chat, "model-b");
        let first = vec![ChatMessage::text(Role::User, "hello")];
        let second = vec![
            ChatMessage::text(Role::User, "hello"),
            ChatMessage::text(Role::User, "unsynced tail"),
        ];
        let mut store = CodecIdentityStore::new();
        store
            .reserialize_if_changed(&session, &codec, &first_config, &first, true)
            .unwrap();

        let outcome = store
            .reserialize_if_changed(&session, &codec, &second_config, &second, false)
            .unwrap();

        assert_eq!(outcome.history_len, 2);
        assert!(outcome.working_hash.is_some());
        assert!(!outcome.advanced_last_good);
        assert_eq!(decode_file(&session.context_path(), &codec), second);
        assert_eq!(
            decode_file(&session.context_last_good_path(), &codec),
            first,
            "pending edit must not advance last-good"
        );
        assert_eq!(sidecar(&session)["model"], "model-b");
    }

    #[test]
    fn malformed_sidecar_is_treated_as_stale_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let session = Session::create_in(tmp.path()).unwrap();
        let codec = NativeCodec::chat();
        let chat_config = config(WireFormat::Chat, "model-a");
        let history = vec![ChatMessage::text(Role::User, "hello")];
        std::fs::write(session.context_codec_path(), b"not json").unwrap();
        let mut store = CodecIdentityStore::new();

        let outcome = store
            .reserialize_if_changed(&session, &codec, &chat_config, &history, true)
            .expect("stale sidecar forces reserialization");
        assert_eq!(outcome.history_len, 1);
        assert_eq!(decode_file(&session.context_path(), &codec), history);
        assert_eq!(sidecar(&session)["model"], "model-a");
    }
}

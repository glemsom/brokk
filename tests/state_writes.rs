//! Behaviour tests for hardened host-owned state writes.

use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

use brokk::config::WireFormat;
use brokk::context_maintenance::MaintenancePolicy;
use brokk::conversation::Conversation;
use brokk::provider::{ChatMessage, ContextCodecError, Role};
use brokk::session::{Session, TranscriptEvent};
use brokk::working_context::{CompactionOutcome, ContextCodec, WorkingContext};

struct TestCodec;

impl ContextCodec for TestCodec {
    fn name(&self) -> &str {
        "test-codec"
    }

    fn wire_format(&self) -> WireFormat {
        WireFormat::Chat
    }

    fn encode_context(&self, messages: &[ChatMessage]) -> serde_json::Value {
        serde_json::json!({
            "messages": messages
                .iter()
                .map(|message| serde_json::json!({
                    "role": message.role.as_str(),
                    "content": message.content,
                }))
                .collect::<Vec<_>>(),
        })
    }

    fn decode_context(&self, bytes: &[u8]) -> Result<Vec<ChatMessage>, ContextCodecError> {
        let value: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|error| ContextCodecError::new(format!("invalid JSON: {error}")))?;
        let items = value
            .get("messages")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| ContextCodecError::new("missing messages"))?;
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
                Ok(ChatMessage::text(
                    role,
                    item["content"].as_str().unwrap_or_default(),
                ))
            })
            .collect()
    }
}

fn working_context(session: &Session) -> WorkingContext {
    let mut context = WorkingContext::new(session.clone(), Conversation::new("seed"));
    context.bind_codec(Arc::new(TestCodec), "model", "base");
    context
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

fn assert_owner_only(path: &Path) {
    assert_eq!(mode(path), 0o600, "{} must be owner-only", path.display());
}

fn assert_no_temp_artifacts(dir: &Path) {
    let leftovers: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp artifacts left behind: {leftovers:?}"
    );
}

fn assert_still_symlink_to(path: &Path, target: &Path) {
    let meta = std::fs::symlink_metadata(path).unwrap();
    assert!(meta.file_type().is_symlink(), "{}", path.display());
    assert_eq!(std::fs::read_link(path).unwrap(), target);
}

fn write_victim(root: &Path, name: &str, contents: &[u8]) -> std::path::PathBuf {
    let path = root.join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

fn replace_with_symlink(path: &Path, target: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("remove {}: {error}", path.display()),
    }
    symlink(target, path).unwrap();
}

#[test]
fn state_files_are_created_owner_only_without_temp_artifacts() {
    let root = tempfile::tempdir().unwrap();
    let session = Session::create_in(root.path()).unwrap();

    assert_owner_only(&session.meta_path());

    session
        .record(&TranscriptEvent::user_message("hello"))
        .unwrap();
    assert_owner_only(&session.transcript_path());

    assert!(session.skill_activations().activate("workspace:deploy:/ws"));
    assert_owner_only(&session.layout().skills_path());

    let mut context = working_context(&session);
    context.sync();
    assert_owner_only(&session.context_path());
    assert_owner_only(&session.context_last_good_path());
    assert_owner_only(&session.context_contracts_path());

    let mut identified = working_context(&session);
    assert!(identified.reserialize_if_codec_changed());
    assert_owner_only(&session.context_codec_path());

    let policy = MaintenancePolicy::new(100_000, 75);
    let mut measured = working_context(&session);
    measured.record_failed_compaction(
        &policy,
        "",
        &CompactionOutcome::Failed {
            reason: "forced failure".to_string(),
            usage: None,
        },
    );
    assert_owner_only(&session.context_maintenance_path());

    assert_no_temp_artifacts(session.dir());
}

#[test]
fn symlinked_transcript_is_refused_without_touching_its_target() {
    let root = tempfile::tempdir().unwrap();
    let session = Session::create_in(root.path()).unwrap();
    let victim = write_victim(root.path(), "victim-transcript", b"do not touch\n");
    replace_with_symlink(&session.transcript_path(), &victim);

    let result = session.record(&TranscriptEvent::user_message("must not land"));

    assert!(result.is_err(), "symlinked transcript must be refused");
    assert_eq!(std::fs::read(&victim).unwrap(), b"do not touch\n");
    assert_still_symlink_to(&session.transcript_path(), &victim);
    assert_no_temp_artifacts(session.dir());
}

#[test]
fn symlinked_context_files_are_refused_without_touching_their_targets() {
    let root = tempfile::tempdir().unwrap();

    // context.json
    let session = Session::create_in(root.path()).unwrap();
    let victim = write_victim(root.path(), "victim-context", b"victim context\n");
    replace_with_symlink(&session.context_path(), &victim);
    working_context(&session).sync();
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim context\n");
    assert_still_symlink_to(&session.context_path(), &victim);
    assert!(
        !session.context_last_good_path().exists(),
        "last-good must not advance when the working write is refused"
    );

    // context.last-good.json
    let session = Session::create_in(root.path()).unwrap();
    let mut context = working_context(&session);
    context.sync();
    let victim = write_victim(root.path(), "victim-last-good", b"victim last good\n");
    replace_with_symlink(&session.context_last_good_path(), &victim);
    context.append_user_message("new message");
    context.sync();
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim last good\n");
    assert_still_symlink_to(&session.context_last_good_path(), &victim);
    let working = std::fs::read_to_string(session.context_path()).unwrap();
    assert!(working.contains("new message"));
    assert_no_temp_artifacts(session.dir());
}

#[test]
fn symlinked_sidecars_and_metadata_are_refused_without_touching_their_targets() {
    let root = tempfile::tempdir().unwrap();

    // context.codec.json
    let session = Session::create_in(root.path()).unwrap();
    let victim = write_victim(root.path(), "victim-codec", b"victim codec\n");
    replace_with_symlink(&session.context_codec_path(), &victim);
    assert!(working_context(&session).reserialize_if_codec_changed());
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim codec\n");
    assert_still_symlink_to(&session.context_codec_path(), &victim);
    assert!(session.context_path().exists());
    assert_no_temp_artifacts(session.dir());

    // context.contracts.json
    let session = Session::create_in(root.path()).unwrap();
    let victim = write_victim(root.path(), "victim-contracts", b"victim contracts\n");
    replace_with_symlink(&session.context_contracts_path(), &victim);
    working_context(&session).sync();
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim contracts\n");
    assert_still_symlink_to(&session.context_contracts_path(), &victim);
    assert!(session.context_path().exists());
    assert_no_temp_artifacts(session.dir());

    // context.maintenance.json
    let session = Session::create_in(root.path()).unwrap();
    let victim = write_victim(root.path(), "victim-maintenance", b"victim maintenance\n");
    replace_with_symlink(&session.context_maintenance_path(), &victim);
    let policy = MaintenancePolicy::new(100_000, 75);
    let mut context = working_context(&session);
    context.record_failed_compaction(
        &policy,
        "",
        &CompactionOutcome::Failed {
            reason: "forced failure".to_string(),
            usage: None,
        },
    );
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim maintenance\n");
    assert_still_symlink_to(&session.context_maintenance_path(), &victim);
    assert_no_temp_artifacts(session.dir());

    // session.json
    let session = Session::create_in(root.path()).unwrap();
    let meta = session.read_meta().unwrap().unwrap();
    let victim = write_victim(root.path(), "victim-meta", b"victim meta\n");
    replace_with_symlink(&session.meta_path(), &victim);
    assert!(session.write_meta(&meta).is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim meta\n");
    assert_still_symlink_to(&session.meta_path(), &victim);
    assert_no_temp_artifacts(session.dir());

    // skills.json
    let session = Session::create_in(root.path()).unwrap();
    let victim = write_victim(root.path(), "victim-skills", b"victim skills\n");
    let skills_path = session.layout().skills_path();
    replace_with_symlink(&skills_path, &victim);
    assert!(session.skill_activations().activate("workspace:deploy:/ws"));
    assert_eq!(std::fs::read(&victim).unwrap(), b"victim skills\n");
    assert_still_symlink_to(&skills_path, &victim);
    assert_no_temp_artifacts(session.dir());
}

#[test]
fn non_regular_state_targets_are_rejected() {
    let root = tempfile::tempdir().unwrap();

    // transcript directory
    let session = Session::create_in(root.path()).unwrap();
    std::fs::create_dir(session.transcript_path()).unwrap();
    assert!(session
        .record(&TranscriptEvent::user_message("nope"))
        .is_err());
    assert!(session.transcript_path().is_dir());

    // context.json directory
    let session = Session::create_in(root.path()).unwrap();
    std::fs::create_dir(session.context_path()).unwrap();
    working_context(&session).sync();
    assert!(session.context_path().is_dir());
    assert!(!session.context_last_good_path().exists());

    // context.last-good.json directory
    let session = Session::create_in(root.path()).unwrap();
    std::fs::create_dir(session.context_last_good_path()).unwrap();
    working_context(&session).sync();
    assert!(session.context_path().is_file());
    assert!(session.context_last_good_path().is_dir());

    // context.codec.json directory
    let session = Session::create_in(root.path()).unwrap();
    std::fs::create_dir(session.context_codec_path()).unwrap();
    assert!(working_context(&session).reserialize_if_codec_changed());
    assert!(session.context_codec_path().is_dir());

    // context.contracts.json directory
    let session = Session::create_in(root.path()).unwrap();
    std::fs::create_dir(session.context_contracts_path()).unwrap();
    working_context(&session).sync();
    assert!(session.context_contracts_path().is_dir());
    assert!(session.context_path().is_file());

    // context.maintenance.json directory
    let session = Session::create_in(root.path()).unwrap();
    std::fs::create_dir(session.context_maintenance_path()).unwrap();
    let policy = MaintenancePolicy::new(100_000, 75);
    working_context(&session).record_failed_compaction(
        &policy,
        "",
        &CompactionOutcome::Failed {
            reason: "forced failure".to_string(),
            usage: None,
        },
    );
    assert!(session.context_maintenance_path().is_dir());

    // session.json directory
    let session = Session::create_in(root.path()).unwrap();
    let meta = session.read_meta().unwrap().unwrap();
    std::fs::remove_file(session.meta_path()).unwrap();
    std::fs::create_dir(session.meta_path()).unwrap();
    assert!(session.write_meta(&meta).is_err());
    assert!(session.meta_path().is_dir());

    // skills.json directory
    let session = Session::create_in(root.path()).unwrap();
    let skills_path = session.layout().skills_path();
    std::fs::create_dir(&skills_path).unwrap();
    assert!(session.skill_activations().activate("workspace:deploy:/ws"));
    assert!(skills_path.is_dir());
    assert_no_temp_artifacts(session.dir());
}

#[test]
fn atomic_rename_replaces_regular_state_files_and_keeps_owner_only_mode() {
    let root = tempfile::tempdir().unwrap();
    let session = Session::create_in(root.path()).unwrap();
    let mut context = working_context(&session);
    context.sync();
    let before_inode = std::fs::symlink_metadata(session.context_path())
        .unwrap()
        .ino();

    context.append_user_message("second");
    context.sync();

    let after_inode = std::fs::symlink_metadata(session.context_path())
        .unwrap()
        .ino();
    assert_ne!(
        before_inode, after_inode,
        "rewrite must go through a new inode and rename"
    );
    let encoded: serde_json::Value =
        serde_json::from_slice(&std::fs::read(session.context_path()).unwrap()).unwrap();
    assert!(encoded.to_string().contains("second"));
    assert_owner_only(&session.context_path());
    assert_owner_only(&session.context_last_good_path());
    assert_no_temp_artifacts(session.dir());
}

//! Hardened helpers for host-owned session state files.
//!
//! See `docs/architecture/core-types.md` (session.rs) for the no-follow, regular-target,
//! owner-only write contract.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::Path;

use uuid::Uuid;

const STATE_FILE_MODE: u32 = 0o600;

fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

fn refuse(path: &Path, kind: io::ErrorKind, reason: &str) -> io::Error {
    io::Error::new(
        kind,
        format!("refusing to write state file {}: {reason}", path.display()),
    )
}

fn validate_metadata(path: &Path, metadata: &std::fs::Metadata) -> io::Result<()> {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(refuse(
            path,
            io::ErrorKind::InvalidInput,
            "target is a symlink",
        ));
    }
    if !file_type.is_file() {
        return Err(refuse(
            path,
            io::ErrorKind::InvalidInput,
            "target is not a regular file",
        ));
    }
    if metadata.uid() != current_uid() {
        return Err(refuse(
            path,
            io::ErrorKind::PermissionDenied,
            "target is not owned by the current user",
        ));
    }
    Ok(())
}

fn validate_directory(path: &Path, metadata: &std::fs::Metadata) -> io::Result<()> {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(refuse(
            path,
            io::ErrorKind::InvalidInput,
            "directory is a symlink",
        ));
    }
    if !file_type.is_dir() {
        return Err(refuse(
            path,
            io::ErrorKind::InvalidInput,
            "path is not a directory",
        ));
    }
    if metadata.uid() != current_uid() {
        return Err(refuse(
            path,
            io::ErrorKind::PermissionDenied,
            "directory is not owned by the current user",
        ));
    }
    Ok(())
}

/// Refuses an existing target that is a symlink, non-regular, or not ours.
/// A missing target is valid because the caller is about to create it.
fn validate_target(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => validate_metadata(path, &metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn set_owner_only(file: &File, path: &Path) -> io::Result<()> {
    let metadata = file.metadata()?;
    validate_metadata(path, &metadata)?;
    // SAFETY: file is an open descriptor we own.
    if unsafe { libc::fchmod(file.as_raw_fd(), STATE_FILE_MODE as libc::mode_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn create_owner_only_temp(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(STATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    set_owner_only(&file, path)?;
    Ok(file)
}

/// Creates `path` as a new owner-only file, refusing an existing symlink or
/// non-regular target and never following a symlink at the target.
pub(crate) fn create_new_owner_only(path: &Path) -> io::Result<File> {
    validate_target(path)?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(STATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    set_owner_only(&file, path)?;
    Ok(file)
}

/// Creates (if needed) and validates an owner-owned directory root that host
/// artifacts are written beneath, refusing a symlink or non-directory root.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => validate_directory(path, &metadata),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path)?;
            let metadata = std::fs::symlink_metadata(path)?;
            validate_directory(path, &metadata)
        }
        Err(error) => Err(error),
    }
}

/// Writes `bytes` to `path` via a hardened sibling temp file and atomic rename.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    validate_target(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    let temp = parent.join(format!(".{name}.tmp-{}", Uuid::now_v7()));
    let result = (|| {
        let mut file = create_owner_only_temp(&temp)?;
        file.write_all(bytes)?;
        drop(file);
        validate_target(path)?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Appends `bytes` to `path`, creating it owner-only on first use and refusing
/// symlink/non-regular/foreign-owned targets. The open itself uses `O_NOFOLLOW`
/// so a target swapped to a symlink after the metadata check cannot be followed.
pub(crate) fn append_owner_only(path: &Path, bytes: &[u8]) -> io::Result<()> {
    validate_target(path)?;
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(STATE_FILE_MODE)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    set_owner_only(&file, path)?;
    file.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn append_creates_a_missing_target_owner_only_and_appends_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");

        append_owner_only(&path, b"first\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first\n");
        assert_eq!(mode(&path), 0o600);

        append_owner_only(&path, b"second\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first\nsecond\n");
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn append_refuses_symlink_and_non_regular_targets_without_touching_them() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"untouched\n").unwrap();
        let link = dir.path().join("link");
        symlink(&victim, &link).unwrap();

        assert!(append_owner_only(&link, b"bad\n").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched\n");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        let directory = dir.path().join("dir");
        std::fs::create_dir(&directory).unwrap();
        assert!(append_owner_only(&directory, b"bad\n").is_err());
        assert!(directory.is_dir());
    }

    #[test]
    fn create_new_and_private_dir_refuse_symlinks_and_create_owner_only_files() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"untouched\n").unwrap();
        let link = dir.path().join("link");
        symlink(&victim, &link).unwrap();

        assert!(create_new_owner_only(&link).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched\n");

        let fresh = dir.path().join("artifact.log");
        create_new_owner_only(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o600);
        assert!(
            create_new_owner_only(&fresh).is_err(),
            "create-new must refuse an existing target"
        );

        let dir_link = dir.path().join("dir-link");
        symlink(&victim, &dir_link).unwrap();
        assert!(ensure_private_dir(&dir_link).is_err());

        let real_dir = dir.path().join("real-dir");
        ensure_private_dir(&real_dir).unwrap();
        assert!(real_dir.is_dir());
    }
}

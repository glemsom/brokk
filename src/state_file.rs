//! Hardened writes for harness-owned session state files.
//!
//! Private state files are written with no-follow semantics: a pre-existing
//! symlink or non-regular target is refused, existing targets must be owned by
//! the current user, and newly created files are owner-only (0600). Atomic
//! writes create a sibling temp file with those same properties before renaming
//! it over a validated regular target.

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

/// Appends `bytes` to `path`, refusing symlink/non-regular targets and keeping
/// the file owner-only. The open itself uses `O_NOFOLLOW` so a target swapped
/// to a symlink after the metadata check cannot be followed.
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

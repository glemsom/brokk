//! Sun-path (>107-byte socket path) workaround for binding and connecting
//! the ctl socket.
//!
//! Linux `sun_path` holds 108 bytes including the NUL terminator, so socket
//! paths longer than 107 bytes fail at bind/connect time with
//! `InvalidInput` ("path must be shorter than SUN_LEN"). Long session roots
//! (deep temp dirs) can push `<session>/brokk.sock` past the cap.
//!
//! The kernel resolves a relative `sun_path` against the caller's current
//! directory at syscall time, so over-long paths are handled by chdir-ing to
//! the socket's parent and binding/connecting the bare file name; the socket
//! file stays visible at its absolute path.
//!
//! INVARIANT: `chdir` is process-wide, so every bind and connect of a ctl
//! socket must go through [`bind_socket`] / [`connect_socket`], which hold
//! the global guard while the cwd is changed. The changed-cwd window only
//! exists for over-long paths; shorter paths never touch the process cwd.

use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Bytes of the path that fit in `sun_path` (108 including the NUL).
const SUN_PATH_MAX: usize = 108;

/// Serializes the chdir critical section process-wide. Short paths never
/// take this lock, and over-long binds/connects are rare, so contention is
/// a non-issue.
static CHDIR_GUARD: Mutex<()> = Mutex::new(());

/// The process cwd at the first over-long operation, captured under the
/// global lock. Restoring always targets this value: a `current_dir()` read
/// while another thread is inside its chdir window would be that thread's
/// socket parent, and restoring it would corrupt later relative-path
/// resolution in other threads.
fn original_cwd() -> PathBuf {
    static ORIGINAL_CWD: OnceLock<PathBuf> = OnceLock::new();
    ORIGINAL_CWD
        .get_or_init(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
        .clone()
}

/// For an over-long absolute path, chdirs to the socket's parent under the
/// global lock and returns a guard that restores the process cwd when
/// dropped. Short paths return `None` and touch nothing.
///
/// The lock is held across the guard's whole life: while an over-long
/// operation runs, the process cwd is the socket's parent, and every path
/// observation at the call site (probe, bind, chmod) must happen inside this
/// scope, because a concurrent window would corrupt relative-path resolution
/// for everything else in the process.
fn over_cap_parent(path: &Path) -> io::Result<Option<LongCwd>> {
    if !path.is_absolute() || path.as_os_str().as_bytes().len() <= SUN_PATH_MAX {
        return Ok(None);
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket path has no parent directory",
            )
        })?;
    let lock = CHDIR_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = original_cwd();
    std::env::set_current_dir(parent)?;
    // The cwd may have been moved by a previous window's restore racing this
    // thread; one retry re-establishes the parent under the lock.
    if std::env::current_dir()? != parent {
        std::env::set_current_dir(parent)?;
    }
    Ok(Some(LongCwd {
        lock: Some(lock),
        previous,
    }))
}

/// The name to bind/connect: while the cwd guard is held, an over-long
/// absolute path uses its bare file name (the cwd is the socket's parent);
/// every other case uses `path` as given.
fn target(path: &Path, held: Option<&LongCwd>) -> PathBuf {
    match held {
        Some(_) => path
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_else(|| path.to_path_buf()),
        None => path.to_path_buf(),
    }
}

/// Restores the process cwd when dropped, then releases the global lock.
struct LongCwd {
    lock: Option<MutexGuard<'static, ()>>,
    previous: PathBuf,
}

impl Drop for LongCwd {
    fn drop(&mut self) {
        // Must not panic in Drop; a failed restore surfaces in later errors.
        let _ = std::env::set_current_dir(&self.previous);
        drop(self.lock.take());
    }
}

/// Binds a Unix listener at `path`, tolerating paths over the `sun_path` cap.
///
/// The bind and the chdir happen under the global lock, so the socket file
/// exists at its absolute path when this fn returns; the returned std
/// listener is adopted by tokio where a runtime is in scope.
pub fn bind_socket(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    let long = over_cap_parent(path)?;
    let listener = std::os::unix::net::UnixListener::bind(target(path, long.as_ref()))?;
    drop(long);
    Ok(listener)
}

/// Reports whether something is actively listening at `path`. A stale socket
/// file cannot be connected to, so `false` means the file can be removed.
pub fn socket_is_live(path: &Path) -> bool {
    // Errors while positioning (e.g. a removed cwd) fall back to probing the
    // path as given; an over-long path then simply reports "not live".
    let long = over_cap_parent(path).ok().flatten();
    std::os::unix::net::UnixStream::connect(target(path, long.as_ref())).is_ok()
}

/// Connects a Unix stream to `path`, tolerating paths over the `sun_path` cap.
///
/// The connect and the chdir happen under the global lock, so the chdir
/// window closes before this fn returns; the returned std stream is adopted
/// by tokio where a runtime is in scope.
pub fn connect_socket(path: &Path) -> io::Result<std::os::unix::net::UnixStream> {
    let long = over_cap_parent(path)?;
    let stream = std::os::unix::net::UnixStream::connect(target(path, long.as_ref()))?;
    drop(long);
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use tempfile::TempDir;

    use super::*;

    /// Deep nesting pushes the socket past the `sun_path` cap; the temp root
    /// alone is not reliably long enough.
    fn deep_socket(tmp: &TempDir, tag: &str) -> std::path::PathBuf {
        let mut path = tmp.path().to_path_buf();
        for i in 0..12 {
            path = path.join(format!("segment-number-{i:02}"));
        }
        std::fs::create_dir_all(&path).unwrap();
        let socket = path.join(format!("brokk-{tag}.sock"));
        assert!(socket.as_os_str().as_bytes().len() > SUN_PATH_MAX);
        socket
    }

    #[test]
    fn short_path_binds_and_connects() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("plain.sock");

        let _listener = bind_socket(&path).unwrap();
        assert!(path.exists());
        let _stream = connect_socket(&path).unwrap();
    }

    #[test]
    fn over_cap_path_binds_connects_and_probes() {
        // The cwd assertions live in the integration-level subagent tests:
        // process cwd is shared with concurrently running tests, so an
        // in-test before/after comparison is racy by construction.
        let tmp = TempDir::new().unwrap();
        let socket = deep_socket(&tmp, "probe");

        let _listener = bind_socket(&socket).unwrap();
        assert!(
            socket.exists(),
            "socket file is visible at the absolute path"
        );
        let _stream = connect_socket(&socket).unwrap();
        assert!(socket_is_live(&socket));
        drop(_listener);
        std::fs::remove_file(&socket).unwrap();
        assert!(!socket_is_live(&socket));
    }

    #[test]
    fn over_cap_bind_failure_is_reported() {
        let tmp = TempDir::new().unwrap();
        let socket = deep_socket(&tmp, "failure");

        let _first = bind_socket(&socket).unwrap();
        let second = bind_socket(&socket);
        assert!(
            matches!(&second, Err(err) if err.kind() == ErrorKind::AddrInUse),
            "a second bind must fail, got {second:?}"
        );
    }
}

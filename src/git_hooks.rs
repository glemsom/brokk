//! Git hook-machinery snapshots and change warnings.
//! Contract: `docs/architecture/sandbox.md` — workspace git hook protection.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Bound on config text read from workspace-writable or included files.
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// The hook-machinery change observed during one sandboxed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHookWarning {
    changes: Vec<String>,
}

impl GitHookWarning {
    pub(crate) fn new(changes: Vec<String>) -> Self {
        Self { changes }
    }

    pub fn changes(&self) -> &[String] {
        &self.changes
    }
}

impl std::fmt::Display for GitHookWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Git hook machinery changed during a sandboxed command: {}; review your hooks before running git",
            self.changes.join("; ")
        )
    }
}

/// Session-wide slot for the latest hook-machinery warning.
///
/// Clones, subagents, and sandbox rebuilds share one state so a warning raised
/// in any agent reaches the live trust rail.
#[derive(Debug, Clone, Default)]
pub struct GitHookWarningState {
    warning: Arc<Mutex<Option<GitHookWarning>>>,
}

impl GitHookWarningState {
    pub fn record(&self, warning: GitHookWarning) {
        let mut guard = self
            .warning
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(warning);
    }

    pub fn get(&self) -> Option<GitHookWarning> {
        self.warning
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// A before/after comparable view of the workspace repository's hook machinery.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct HookSnapshot {
    hooks_path: Option<String>,
    dirs: BTreeMap<PathBuf, BTreeMap<String, HookEntry>>,
}

/// Snapshot token held around one command so before/after policy stays here.
pub(crate) struct HookWatch {
    before: HookSnapshot,
}

impl HookWatch {
    pub(crate) fn start(workspace: &Path) -> Self {
        Self {
            before: snapshot(workspace),
        }
    }

    pub(crate) fn finish(self, workspace: &Path) -> Option<GitHookWarning> {
        diff(self.before, snapshot(workspace))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookKind {
    File,
    Symlink,
    Dir,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HookEntry {
    kind: HookKind,
    executable: bool,
    digest: Option<u64>,
    len: u64,
}

/// Captures the current hook configuration, default hook directory, and any
/// directory named by `core.hooksPath` for `workspace`.
pub(crate) fn snapshot(workspace: &Path) -> HookSnapshot {
    snapshot_with_env(workspace, &GitConfigEnv::from_env())
}

fn snapshot_with_env(workspace: &Path, env: &GitConfigEnv) -> HookSnapshot {
    let Some((git_dir, common_dir)) = resolve_git_dirs(workspace) else {
        return HookSnapshot::default();
    };
    let hooks_path = read_hooks_path(&common_dir, &git_dir, env);
    let mut dirs = BTreeMap::new();
    for dir in hook_directories(workspace, &common_dir, hooks_path.as_deref()) {
        let entries = snapshot_dir(&dir);
        if !entries.is_empty() {
            dirs.insert(dir, entries);
        }
    }
    HookSnapshot { hooks_path, dirs }
}

/// Returns a warning when the hook machinery differs between `before` and
/// `after`; `None` means nothing that executes host-side hooks changed.
pub(crate) fn diff(before: HookSnapshot, after: HookSnapshot) -> Option<GitHookWarning> {
    let mut changes = Vec::new();
    if before.hooks_path != after.hooks_path {
        changes.push(match (&before.hooks_path, &after.hooks_path) {
            (None, Some(to)) => format!("core.hooksPath set to {to}"),
            (Some(from), None) => format!("core.hooksPath unset (was {from})"),
            (Some(from), Some(to)) => format!("core.hooksPath changed from {from} to {to}"),
            (None, None) => unreachable!(),
        });
    }

    let mut paths: BTreeSet<&PathBuf> = BTreeSet::new();
    paths.extend(before.dirs.keys());
    paths.extend(after.dirs.keys());
    for path in paths {
        let empty = BTreeMap::new();
        let old_map = before.dirs.get(path).unwrap_or(&empty);
        let new_map = after.dirs.get(path).unwrap_or(&empty);
        let mut names: BTreeSet<&String> = BTreeSet::new();
        names.extend(old_map.keys());
        names.extend(new_map.keys());
        for name in names {
            let old = old_map.get(name);
            let new = new_map.get(name);
            if old == new {
                continue;
            }
            let full = path.join(name);
            match (old, new) {
                (None, Some(entry)) => changes.push(format!(
                    "new {}hook {}",
                    if entry.executable { "executable " } else { "" },
                    full.display()
                )),
                (Some(_), None) => changes.push(format!("removed hook {}", full.display())),
                (Some(_), Some(entry)) => changes.push(format!(
                    "modified {}hook {}",
                    if entry.executable { "executable " } else { "" },
                    full.display()
                )),
                (None, None) => unreachable!(),
            }
        }
    }

    (!changes.is_empty()).then(|| GitHookWarning::new(changes))
}

fn resolve_git_dirs(workspace: &Path) -> Option<(PathBuf, PathBuf)> {
    for dir in workspace.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(meta) = fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir()
            || (meta.file_type().is_symlink()
                && fs::metadata(&dot_git).is_ok_and(|target| target.is_dir()))
        {
            let git_dir = dot_git;
            let common = common_dir(&git_dir);
            return Some((git_dir, common));
        }
        if meta.is_file() {
            let content = read_stable_text(&dot_git)?;
            let rest = content.trim().strip_prefix("gitdir:")?.trim();
            let path = PathBuf::from(rest);
            let git_dir = if path.is_absolute() {
                clean_path(&path)
            } else {
                clean_path(&dir.join(path))
            };
            let common = common_dir(&git_dir);
            return Some((git_dir, common));
        }
    }
    None
}

fn common_dir(git_dir: &Path) -> PathBuf {
    let Some(content) = read_stable_text(&git_dir.join("commondir")) else {
        return git_dir.to_path_buf();
    };
    let path = PathBuf::from(content.trim());
    if path.is_absolute() {
        clean_path(&path)
    } else {
        clean_path(&git_dir.join(path))
    }
}

fn hook_directories(workspace: &Path, common_dir: &Path, hooks_path: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = vec![clean_path(&common_dir.join("hooks"))];
    if let Some(value) = hooks_path {
        let configured = resolve_hooks_path(workspace, value);
        if !dirs.contains(&configured) {
            dirs.push(configured);
        }
    }
    dirs
}

fn resolve_hooks_path(workspace: &Path, value: &str) -> PathBuf {
    let path = expand_tilde(value);
    if path.is_absolute() {
        clean_path(&path)
    } else {
        clean_path(&workspace.join(path))
    }
}

/// Host git configuration sources that can affect the effective
/// `core.hooksPath`. Injectable so tests never mutate process-global env.
#[derive(Debug, Clone, Default)]
struct GitConfigEnv {
    home: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    git_config_global: Option<PathBuf>,
    git_config_system: Option<PathBuf>,
    git_config_nosystem: bool,
}

impl GitConfigEnv {
    fn from_env() -> Self {
        let path_var = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let bool_var = |name: &str| {
            std::env::var_os(name).is_some_and(|value| {
                let value = value.to_string_lossy().to_ascii_lowercase();
                !matches!(value.as_str(), "" | "0" | "false" | "no" | "off")
            })
        };
        Self {
            home: path_var("HOME").or_else(dirs::home_dir),
            xdg_config_home: path_var("XDG_CONFIG_HOME"),
            git_config_global: path_var("GIT_CONFIG_GLOBAL"),
            git_config_system: path_var("GIT_CONFIG_SYSTEM"),
            git_config_nosystem: bool_var("GIT_CONFIG_NOSYSTEM"),
        }
    }

    fn system_files(&self) -> Vec<PathBuf> {
        if self.git_config_nosystem {
            return Vec::new();
        }
        vec![self
            .git_config_system
            .clone()
            .unwrap_or_else(|| PathBuf::from("/etc/gitconfig"))]
    }

    fn global_files(&self) -> Vec<PathBuf> {
        if let Some(path) = &self.git_config_global {
            return vec![path.clone()];
        }
        let mut files = Vec::new();
        if let Some(home) = &self.home {
            let xdg = self
                .xdg_config_home
                .clone()
                .unwrap_or_else(|| home.join(".config"));
            files.push(xdg.join("git").join("config"));
            files.push(home.join(".gitconfig"));
        }
        files
    }
}

fn read_hooks_path(common_dir: &Path, git_dir: &Path, env: &GitConfigEnv) -> Option<String> {
    let mut value = None;
    let mut candidates = env.system_files();
    candidates.extend(env.global_files());
    candidates.push(common_dir.join("config"));
    if common_dir != git_dir {
        candidates.push(git_dir.join("config"));
    }
    candidates.push(git_dir.join("config.worktree"));
    for path in candidates {
        parse_config_file(&path, 0, &mut value);
    }
    value
}

fn read_stable_text(path: &Path) -> Option<String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn parse_config_file(path: &Path, depth: usize, value: &mut Option<String>) {
    if depth > 8 {
        return;
    }
    let Some(text) = read_stable_text(path) else {
        return;
    };
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[') {
            if let Some((header, _)) = header.split_once(']') {
                let name = header.split_whitespace().next().unwrap_or("");
                section = name.trim_matches('"').to_ascii_lowercase();
            }
            continue;
        }
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let parsed = parse_value(raw_value);
        if section == "core" && key == "hookspath" {
            *value = (!parsed.is_empty()).then_some(parsed);
        } else if (section == "include" || section == "includeif")
            && key == "path"
            && !parsed.is_empty()
        {
            let include = expand_tilde(&parsed);
            let include = if include.is_absolute() {
                include
            } else {
                path.parent().unwrap_or(Path::new(".")).join(include)
            };
            parse_config_file(&include, depth + 1, value);
        }
    }
}

fn parse_value(raw: &str) -> String {
    let mut out = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in raw.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => in_quotes = !in_quotes,
            '#' | ';' if !in_quotes => break,
            _ => out.push(ch),
        }
    }
    out.trim().to_string()
}

fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    } else if let Some(rest) = value.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(value)
}

fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn snapshot_dir(path: &Path) -> BTreeMap<String, HookEntry> {
    let mut entries = BTreeMap::new();
    let Ok(read_dir) = fs::read_dir(path) else {
        return entries;
    };
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // `.sample` files are never executed as hooks.
        if name.ends_with(".sample") {
            continue;
        }
        let file_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&file_path) else {
            continue;
        };
        let file_type = meta.file_type();
        let kind = if file_type.is_file() {
            HookKind::File
        } else if file_type.is_symlink() {
            HookKind::Symlink
        } else if file_type.is_dir() {
            HookKind::Dir
        } else {
            HookKind::Other
        };
        let executable = fs::metadata(&file_path)
            .is_ok_and(|target| target.is_file() && target.permissions().mode() & 0o111 != 0);
        let digest = if file_type.is_file() {
            fs::read(&file_path).ok().map(|bytes| hash_bytes(&bytes))
        } else if file_type.is_symlink() {
            fs::read_link(&file_path).ok().map(|target| {
                let mut hasher = DefaultHasher::new();
                target.as_os_str().hash(&mut hasher);
                if let Ok(bytes) = fs::read(&file_path) {
                    bytes.hash(&mut hasher);
                }
                hasher.finish()
            })
        } else {
            None
        };
        entries.insert(
            name,
            HookEntry {
                kind,
                executable,
                digest,
                len: meta.len(),
            },
        );
    }
    entries
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn env_for(root: &Path) -> GitConfigEnv {
        GitConfigEnv {
            home: Some(root.join("home")),
            xdg_config_home: Some(root.join("config")),
            git_config_system: Some(root.join("etc/gitconfig")),
            ..GitConfigEnv::default()
        }
    }

    #[test]
    fn resolves_git_dir_from_directory_dot_git_and_gitdir_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let workspace = root.join("workspace");
        fs::create_dir_all(workspace.join(".git")).unwrap();
        let (git_dir, common) = resolve_git_dirs(&workspace).unwrap();
        assert_eq!(git_dir, workspace.join(".git"));
        assert_eq!(common, git_dir);

        let linked = root.join("linked");
        fs::create_dir_all(&linked).unwrap();
        write(&linked.join(".git"), "gitdir: ../real-gitdir\n");
        let (git_dir, common) = resolve_git_dirs(&linked).unwrap();
        assert_eq!(git_dir, root.join("real-gitdir"));
        assert_eq!(common, root.join("real-gitdir"));

        let nested = workspace.join("a/b");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(resolve_git_dirs(&nested).unwrap().0, workspace.join(".git"));
        assert!(resolve_git_dirs(root).is_none());
    }

    #[test]
    fn commondir_resolves_relative_and_absolute_linked_worktree_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git_dir = root.join("worktrees/wt");
        fs::create_dir_all(&git_dir).unwrap();
        assert_eq!(common_dir(&git_dir), git_dir);

        write(&git_dir.join("commondir"), "../..\n");
        assert_eq!(common_dir(&git_dir), root.to_path_buf());

        let absolute = root.join("main.git");
        write(
            &git_dir.join("commondir"),
            &format!("{}\n", absolute.display()),
        );
        assert_eq!(common_dir(&git_dir), absolute);
    }

    #[test]
    fn config_parser_reads_quoted_values_comments_and_includes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let included = root.join("included/hooks.conf");
        write(
            &included,
            "[core]\n  hooksPath = \"/tmp/hooks #1\" ; trailing comment\n",
        );
        let config = root.join("config");
        write(
            &config,
            &format!(
                "[core]\n  hooksPath = /tmp/initial\n[include]\n  path = {}\n",
                included.display()
            ),
        );
        let mut value = None;
        parse_config_file(&config, 0, &mut value);
        assert_eq!(value.as_deref(), Some("/tmp/hooks #1"));

        let escaped = root.join("escaped.conf");
        write(&escaped, "[core]\nhooksPath = \"a\\\"b\\\\c\"\n");
        let mut value = None;
        parse_config_file(&escaped, 0, &mut value);
        assert_eq!(value.as_deref(), Some("a\"b\\c"));

        let relative = root.join("nested/one.conf");
        write(&relative, "[include]\npath = ../two.conf\n");
        write(
            &root.join("nested/../two.conf"),
            "[core]\nhooksPath = /tmp/two\n",
        );
        let mut value = None;
        parse_config_file(&relative, 0, &mut value);
        assert_eq!(value.as_deref(), Some("/tmp/two"));
    }

    #[test]
    fn config_reader_ignores_oversized_and_non_regular_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let oversized = root.join("huge-config");
        write(
            &oversized,
            &format!(
                "[core]\nhooksPath = /huge\n#{}",
                "x".repeat(MAX_CONFIG_BYTES as usize)
            ),
        );
        assert!(read_stable_text(&oversized).is_none());

        let fifo = root.join("fifo-config");
        let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        assert!(read_stable_text(&fifo).is_none());
    }

    #[test]
    fn resolve_hooks_path_handles_relative_absolute_and_tilde() {
        let workspace = Path::new("/work/project");
        assert_eq!(
            resolve_hooks_path(workspace, "../shared-hooks"),
            PathBuf::from("/work/shared-hooks")
        );
        assert_eq!(
            resolve_hooks_path(workspace, "/opt/hooks/./x/../y"),
            PathBuf::from("/opt/hooks/y")
        );
        if let Some(home) = dirs::home_dir() {
            assert_eq!(resolve_hooks_path(workspace, "~/hooks"), home.join("hooks"));
        }
    }

    #[test]
    fn system_and_global_config_contribute_hooks_path_with_local_precedence() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let workspace = root.join("workspace");
        fs::create_dir_all(workspace.join(".git")).unwrap();
        let system = root.join("etc/gitconfig");
        let global = root.join("home/.gitconfig");
        write(&system, "[core]\nhooksPath = /system-hooks\n");
        write(&global, "[core]\nhooksPath = /global-hooks\n");
        let env = env_for(root);

        let snapshot = snapshot_with_env(&workspace, &env);
        assert_eq!(snapshot.hooks_path.as_deref(), Some("/global-hooks"));

        write(
            &workspace.join(".git/config"),
            "[core]\nhooksPath = /local-hooks\n",
        );
        let snapshot = snapshot_with_env(&workspace, &env);
        assert_eq!(snapshot.hooks_path.as_deref(), Some("/local-hooks"));

        fs::remove_file(&global).unwrap();
        let snapshot = snapshot_with_env(&workspace, &env);
        assert_eq!(snapshot.hooks_path.as_deref(), Some("/local-hooks"));

        fs::remove_file(workspace.join(".git/config")).unwrap();
        let snapshot = snapshot_with_env(&workspace, &env);
        assert_eq!(snapshot.hooks_path.as_deref(), Some("/system-hooks"));

        let no_system = GitConfigEnv {
            git_config_nosystem: true,
            ..env.clone()
        };
        assert_eq!(snapshot_with_env(&workspace, &no_system).hooks_path, None);

        let overridden = GitConfigEnv {
            git_config_global: Some(root.join("custom-global")),
            git_config_system: Some(root.join("custom-system")),
            ..GitConfigEnv::default()
        };
        write(
            &root.join("custom-system"),
            "[core]\nhooksPath = /custom-system\n",
        );
        write(
            &root.join("custom-global"),
            "[core]\nhooksPath = /custom-global\n",
        );
        assert_eq!(
            snapshot_with_env(&workspace, &overridden)
                .hooks_path
                .as_deref(),
            Some("/custom-global")
        );
    }

    #[test]
    fn snapshot_includes_global_external_hooks_dir_and_detects_planted_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let workspace = root.join("workspace");
        fs::create_dir_all(workspace.join(".git/hooks")).unwrap();
        let external = root.join("workspace/hooks-dir");
        fs::create_dir_all(&external).unwrap();
        let global = root.join("home/.gitconfig");
        write(
            &global,
            &format!("[core]\n\thooksPath = {}\n", external.display()),
        );
        let env = env_for(root);

        let before = snapshot_with_env(&workspace, &env);
        assert_eq!(
            before.hooks_path.as_deref(),
            Some(external.to_string_lossy().as_ref())
        );
        write(&external.join("pre-commit"), "#!/bin/sh\ntrue\n");
        let after = snapshot_with_env(&workspace, &env);
        let warning = diff(before, after).expect("planted hook in global hooks dir must warn");
        assert!(
            warning
                .to_string()
                .contains(&external.join("pre-commit").display().to_string()),
            "{warning}"
        );
    }
}

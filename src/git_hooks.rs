//! Git hook-machinery snapshots for workspace integrity detection.
//!
//! A sandboxed command can write into the workspace, including `.git`. Hook
//! files and `core.hooksPath` are the one part of a repository whose contents
//! execute outside the sandbox on a later host-side git operation, so the bash
//! path compares this snapshot before and after each command and surfaces any
//! change rather than silently trusting the workspace write boundary.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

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

/// A before/after comparable view of the workspace repository's hook machinery.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct HookSnapshot {
    hooks_path: Option<String>,
    dirs: BTreeMap<PathBuf, BTreeMap<String, HookEntry>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HookEntry {
    kind: &'static str,
    executable: bool,
    digest: Option<u64>,
    len: u64,
}

/// Captures the current hook configuration, default hook directory, and any
/// directory named by `core.hooksPath` for `workspace`.
pub(crate) fn snapshot(workspace: &Path) -> HookSnapshot {
    let Some((git_dir, common_dir)) = resolve_git_dirs(workspace) else {
        return HookSnapshot::default();
    };
    let hooks_path = read_hooks_path(&common_dir, &git_dir);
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
            let content = fs::read_to_string(&dot_git).ok()?;
            let rest = content.trim().strip_prefix("gitdir:")?.trim();
            let path = PathBuf::from(rest);
            let git_dir = if path.is_absolute() {
                path
            } else {
                dir.join(path)
            };
            let common = common_dir(&git_dir);
            return Some((git_dir, common));
        }
    }
    None
}

fn common_dir(git_dir: &Path) -> PathBuf {
    let Ok(content) = fs::read_to_string(git_dir.join("commondir")) else {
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

fn read_hooks_path(common_dir: &Path, git_dir: &Path) -> Option<String> {
    let mut value = None;
    let mut candidates = vec![common_dir.join("config")];
    if common_dir != git_dir {
        candidates.push(git_dir.join("config"));
    }
    candidates.push(git_dir.join("config.worktree"));
    for path in candidates {
        parse_config_file(&path, 0, &mut value);
    }
    value
}

fn parse_config_file(path: &Path, depth: usize, value: &mut Option<String>) {
    if depth > 8 {
        return;
    }
    let Ok(text) = fs::read_to_string(path) else {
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
            "file"
        } else if file_type.is_symlink() {
            "symlink"
        } else if file_type.is_dir() {
            "dir"
        } else {
            "other"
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

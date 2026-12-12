use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result};

use crate::storage::cow::atomic_write_bytes;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GitHeadInfo {
    pub is_repo: bool,
    pub head_sha: Option<String>,
    pub branch: Option<String>,
}

fn run_git_piped(root: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
}

pub fn head_info(root: &Path) -> GitHeadInfo {
    let Ok(out) = run_git_piped(root, &["rev-parse", "--is-inside-work-tree"]) else {
        return GitHeadInfo::default();
    };
    if !out.status.success() || String::from_utf8_lossy(&out.stdout).trim() != "true" {
        return GitHeadInfo::default();
    }

    let head_sha = run_git_piped(root, &["rev-parse", "--verify", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let branch = run_git_piped(root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    GitHeadInfo {
        is_repo: true,
        head_sha,
        branch,
    }
}

fn resolve_git_info_exclude(root: &Path) -> Option<PathBuf> {
    if let Ok(out) = run_git_piped(root, &["rev-parse", "--git-path", "info/exclude"])
        && out.status.success()
    {
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !raw.is_empty() {
            let p = PathBuf::from(&raw);
            return Some(if p.is_absolute() { p } else { root.join(p) });
        }
    }
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git.join("info").join("exclude"));
    }
    None
}

/// Idempotently add `.unwipe/` to `.git/info/exclude` without touching `.git/` history or refs.
/// Returns `Ok(true)` if `.git/info/exclude` was updated, `Ok(false)` if already present or not a git repo.
pub fn ensure_git_exclude(root: &Path) -> Result<bool> {
    let Some(exclude_path) = resolve_git_info_exclude(root) else {
        return Ok(false);
    };

    let existing = if exclude_path.exists() {
        fs::read_to_string(&exclude_path)
            .with_context(|| format!("failed to read {}", exclude_path.display()))?
    } else {
        String::new()
    };

    let already_present = existing
        .lines()
        .map(str::trim)
        .any(|line| line == ".unwipe/" || line == ".unwipe");
    if already_present {
        return Ok(false);
    }

    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(".unwipe/\n");

    atomic_write_bytes(&exclude_path, updated.as_bytes(), false, Some(0o644))?;
    Ok(true)
}

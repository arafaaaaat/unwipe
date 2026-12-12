use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail};

use crate::error::UnwipeError;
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

fn run_git_checked(root: &Path, args: &[&str]) -> Result<()> {
    let out = run_git_piped(root, args)
        .with_context(|| format!("failed to invoke git {}", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(UnwipeError::GitCommandFailed {
            cmd: format!("git {}", args.join(" ")),
            stderr,
        }
        .into());
    }
    Ok(())
}

/// Spawn `git worktree add -b <branch> <target_dir>` with piped stdio (never inheriting stdout).
pub fn git_worktree_add(root: &Path, branch: &str, target_dir: &Path) -> Result<()> {
    if branch.starts_with('-') {
        bail!("invalid git branch name '{branch}'");
    }
    let dir_str = target_dir.to_str().with_context(|| {
        format!(
            "non-UTF-8 worktree path is unsupported: {}",
            target_dir.display()
        )
    })?;
    if dir_str.starts_with('-') {
        bail!("invalid worktree path '{dir_str}'");
    }
    run_git_checked(root, &["worktree", "add", "-b", branch, dir_str])
}

/// Remove a git worktree via `git worktree remove --force <target_dir>` with piped stdio.
pub fn git_worktree_remove(root: &Path, target_dir: &Path) -> Result<()> {
    let dir_str = target_dir.to_str().with_context(|| {
        format!(
            "non-UTF-8 worktree path is unsupported: {}",
            target_dir.display()
        )
    })?;
    if dir_str.starts_with('-') {
        bail!("invalid worktree path '{dir_str}'");
    }
    if target_dir.exists() {
        run_git_checked(root, &["worktree", "remove", "--force", dir_str])?;
    } else {
        let _ = run_git_piped(root, &["worktree", "prune"]);
    }
    Ok(())
}

/// Attempt `git branch -d <branch>` (safe delete). Returns `Ok(true)` if deleted,
/// `Ok(false)` if kept due to unmerged commits or missing branch.
pub fn git_branch_delete_safe(root: &Path, branch: &str) -> Result<bool> {
    if branch.starts_with('-') {
        bail!("invalid git branch name '{branch}'");
    }
    let out = run_git_piped(root, &["branch", "-d", branch])
        .with_context(|| format!("failed to delete git branch '{branch}'"))?;
    if out.status.success() {
        Ok(true)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !stderr.is_empty() && !stderr.contains("not found") {
            eprintln!("warning: kept branch '{branch}': {stderr}");
        }
        Ok(false)
    }
}

/// Force-delete a newly created branch during rollback of a failed `branch create`.
pub fn git_branch_delete_force(root: &Path, branch: &str) {
    if !branch.starts_with('-') {
        let _ = run_git_piped(root, &["branch", "-D", branch]);
    }
}

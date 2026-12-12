use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::hooks::{
    load_json_object, read_stdin_json_bounded, resolve_project_dir_with, save_json_atomic,
    upsert_hook_event,
};
use crate::storage::{config_path, find_initialized_root, unwipe_dir};
use crate::worktree::{create_worktree, remove_worktree};

pub fn install(root: &Path, abs_exe: &str, shared: bool, strict: bool) -> Result<PathBuf> {
    let settings_path = if shared {
        root.join(".claude").join("settings.json")
    } else {
        root.join(".claude").join("settings.local.json")
    };

    let mut settings = load_json_object(&settings_path)?;
    let strict_flag = if strict { " --strict" } else { "" };

    upsert_hook_event(
        &mut settings,
        "PreToolUse",
        Some("Bash"),
        &format!("{abs_exe} hook run claude{strict_flag}"),
    )?;
    upsert_hook_event(
        &mut settings,
        "WorktreeCreate",
        None,
        &format!("{abs_exe} hook worktree-create"),
    )?;
    upsert_hook_event(
        &mut settings,
        "WorktreeRemove",
        None,
        &format!("{abs_exe} hook worktree-remove"),
    )?;

    save_json_atomic(&settings_path, &settings)?;
    Ok(settings_path)
}

fn resolve_main_repo_root(hint: &Path) -> PathBuf {
    let out = Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(hint)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    if let Ok(o) = out
        && o.status.success()
    {
        let raw = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if !raw.is_empty() {
            let p = PathBuf::from(&raw);
            let abs = if p.is_absolute() { p } else { hint.join(p) };
            if let Some(parent) = abs.parent() {
                return parent.to_path_buf();
            }
        }
    }

    hint.to_path_buf()
}

/// Fail-closed Claude Code `WorktreeCreate` handler: prints ONLY the single absolute worktree path
/// to `stdout`, or prints nothing to `stdout` and exits non-zero on error.
pub fn handle_worktree_create() -> Result<()> {
    let payload = read_stdin_json_bounded()?;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("WorktreeCreate payload missing non-empty 'name'")?;

    let cwd = resolve_project_dir_with(&payload, &["CLAUDE_PROJECT_DIR"], false)?;
    let repo_root = if config_path(&unwipe_dir(&cwd)).is_file() {
        cwd
    } else {
        resolve_main_repo_root(&cwd)
    };

    let record = create_worktree(&repo_root, name, None)?;
    println!("{}", record.path);
    Ok(())
}

/// Claude Code `WorktreeRemove` handler: reads `{ "worktree_path": "..." }`, drops cloned DBs,
/// removes worktree, and updates `.unwipe/index.json` with empty `stdout`.
pub fn handle_worktree_remove() -> Result<()> {
    let payload = read_stdin_json_bounded()?;
    let target = payload
        .get("worktree_path")
        .or_else(|| payload.get("path"))
        .or_else(|| payload.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("WorktreeRemove payload missing 'worktree_path'")?;

    let hint = if let Some(root) = find_initialized_root(Path::new(target)) {
        root
    } else {
        let cwd = resolve_project_dir_with(&payload, &["CLAUDE_PROJECT_DIR"], false)?;
        if config_path(&unwipe_dir(&cwd)).is_file() {
            cwd
        } else {
            let wt = Path::new(target);
            if wt.is_dir() {
                resolve_main_repo_root(wt)
            } else {
                resolve_main_repo_root(&cwd)
            }
        }
    };

    remove_worktree(&hint, target)?;
    Ok(())
}

#![forbid(unsafe_code)]

pub mod cli;
pub mod config;
pub mod drivers;
pub mod error;
pub mod git;
pub mod hooks;
pub mod manifest;
pub mod storage;
pub mod worktree;

use std::path::Path;

use anyhow::Result;

use crate::cli::{BranchCommand, Cli, Command, HookCommand};
use crate::config::init_project;
use crate::drivers::files::{
    diff_workspace, list_snapshots, prune_snapshots, snap_workspace, undo_workspace,
};
use crate::hooks::claude::{handle_worktree_create, handle_worktree_remove};
use crate::hooks::{install_hooks, run_pre_tool_hook};
use crate::worktree::{create_worktree, list_worktrees, remove_worktree};

pub fn run_in(root: &Path, cli: Cli) -> Result<()> {
    match cli.command {
        Command::Init => {
            let summary = init_project(root)?;
            let status = if summary.already_initialized {
                "already initialized"
            } else {
                "initialized"
            };
            println!(
                "unwipe {status} in {} (git={}, env_files={}, databases={})",
                summary.root.display(),
                summary.git_detected,
                summary.env_files_detected.len(),
                summary.databases_detected
            );
        }
        Command::Snap { message } => {
            let out = snap_workspace(root, message, "manual")?;
            let msg = out
                .manifest
                .message
                .as_deref()
                .map(|m| format!(" \"{m}\""))
                .unwrap_or_default();
            let dbs = if out.manifest.databases.is_empty() {
                String::new()
            } else {
                let joined = out
                    .manifest
                    .databases
                    .iter()
                    .map(|d| d.summary.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(" + {joined}")
            };
            println!(
                "Snapshot {} ({} files{}){} in {}ms",
                out.manifest.id,
                out.manifest.files.len(),
                dbs,
                msg,
                out.elapsed_ms
            );
        }
        Command::List => {
            let index = list_snapshots(root)?;
            if index.snapshots.is_empty() {
                println!("No snapshots yet. Run `unwipe snap` to create one.");
                return Ok(());
            }
            for s in &index.snapshots {
                let head_mark = if index.head.as_deref() == Some(s.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                let branch = s.git_branch.as_deref().unwrap_or("-");
                let msg = s.message.as_deref().unwrap_or("");
                let db = if s.db_summary.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", s.db_summary)
                };
                println!(
                    "{head_mark} {}  {}  ({})  {}  {} files{}  {}",
                    s.id, s.created_at, branch, s.trigger, s.file_count, db, msg
                );
            }
        }
        Command::Undo {
            snap_id,
            no_safety_snap,
        } => {
            let out = undo_workspace(root, snap_id.as_deref(), no_safety_snap)?;
            if let Some(safety_id) = &out.safety_snap_id {
                println!("Saved pre-undo safety snapshot {safety_id}");
            }
            let dbs = if out.restored_db_summaries.is_empty() {
                String::new()
            } else {
                format!(" + {}", out.restored_db_summaries.join(", "))
            };
            println!(
                "Restored {} ({} files written, {} removed{}) in {}ms",
                out.target_id, out.restored_files, out.deleted_files, dbs, out.elapsed_ms
            );
        }
        Command::Diff { snap_id } => {
            let diff = diff_workspace(root, snap_id.as_deref())?;
            let no_db_changes = diff.sqlite_diffs.iter().all(|d| d.is_empty())
                && diff.pg_diffs.iter().all(|d| d.is_empty());
            if diff.added.is_empty()
                && diff.modified.is_empty()
                && diff.deleted.is_empty()
                && no_db_changes
            {
                println!("No changes since {}", diff.target_id);
                return Ok(());
            }
            println!("Diff against {}:", diff.target_id);
            for p in &diff.added {
                println!("  + {p}");
            }
            for p in &diff.modified {
                println!("  ~ {p}");
            }
            for p in &diff.deleted {
                println!("  - {p}");
            }
            for (kind, db) in diff
                .sqlite_diffs
                .iter()
                .map(|d| ("sqlite", d))
                .chain(diff.pg_diffs.iter().map(|d| ("postgres", d)))
            {
                if db.is_empty() {
                    continue;
                }
                println!("  {kind}({}):", db.name);
                for (t, rows) in &db.added_tables {
                    println!("    + table {t} ({rows} rows)");
                }
                for (t, rows) in &db.dropped_tables {
                    println!("    - table {t} ({rows} rows)");
                }
                for (t, old_rows, new_rows) in &db.changed_tables {
                    println!("    ~ table {t} ({old_rows} -> {new_rows} rows)");
                }
            }
        }
        Command::Prune { keep } => {
            let out = prune_snapshots(root, keep)?;
            let pg = if out.removed_pg_templates > 0 {
                format!(", {} postgres template(s)", out.removed_pg_templates)
            } else {
                String::new()
            };
            println!(
                "Pruned {} snapshot(s), {} blob(s){} ({} kept)",
                out.removed_snapshots.len(),
                out.removed_blobs,
                pg,
                out.kept_snapshots
            );
        }
        Command::Branch(args) => match args.command {
            BranchCommand::Create { name, path } => {
                let start = std::time::Instant::now();
                let rec = create_worktree(root, &name, path.as_deref())?;
                let dbs = if rec.databases.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", rec.databases.join(", "))
                };
                println!(
                    "Created worktree '{}' (branch {}) at {}{} in {}ms",
                    rec.name,
                    rec.branch,
                    rec.path,
                    dbs,
                    start.elapsed().as_millis()
                );
            }
            BranchCommand::Remove { name } => {
                let start = std::time::Instant::now();
                let rec = remove_worktree(root, &name)?;
                println!(
                    "Removed worktree '{}' at {} in {}ms",
                    rec.name,
                    rec.path,
                    start.elapsed().as_millis()
                );
            }
            BranchCommand::List => {
                let wts = list_worktrees(root)?;
                if wts.is_empty() {
                    println!("No active worktrees.");
                    return Ok(());
                }
                for rec in wts {
                    let dbs = if rec.databases.is_empty() {
                        "no databases".to_string()
                    } else {
                        rec.databases.join(", ")
                    };
                    println!("{}  {}  {}  [{}]", rec.slug, rec.branch, rec.path, dbs);
                }
            }
        },
        Command::Hook(args) => match args.command {
            HookCommand::Install {
                target,
                shared,
                strict,
            } => {
                let report = install_hooks(root, target, shared, strict)?;
                for path in &report.files {
                    println!("Installed hook config at {}", path.display());
                }
                for note in &report.notes {
                    println!("note: {note}");
                }
            }
            HookCommand::Run { harness, strict } => {
                run_pre_tool_hook(harness, strict)?;
            }
            HookCommand::WorktreeCreate => {
                handle_worktree_create()?;
            }
            HookCommand::WorktreeRemove => {
                handle_worktree_remove()?;
            }
        },
    }
    Ok(())
}

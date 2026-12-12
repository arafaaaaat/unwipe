use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "unwipe",
    version,
    about = "Sub-second atomic undo and database branching for local files, SQLite, and PostgreSQL"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Auto-detect .git, monorepo .env*, SQLite files, and local Postgres
    Init,
    /// Create atomic snapshot of files and configured databases
    Snap {
        /// Optional snapshot message
        message: Option<String>,
    },
    /// Show snapshot timeline
    List,
    /// Save pre-undo safety snapshot, then restore files and databases
    Undo {
        /// Snapshot ID, unique prefix, or unique 4-hex suffix (defaults to latest)
        snap_id: Option<String>,
        /// Skip taking a pre-undo safety snapshot before restoring
        #[arg(long)]
        no_safety_snap: bool,
    },
    /// Show changed files and database deltas relative to a snapshot
    Diff {
        /// Snapshot ID, unique prefix, or unique 4-hex suffix (defaults to latest)
        snap_id: Option<String>,
    },
    /// Garbage-collect old snapshots, unreferenced blobs, and template DBs
    Prune {
        /// Number of most recent snapshots to keep
        #[arg(long, default_value_t = 20)]
        keep: usize,
    },
    /// Manage isolated git worktrees with per-worktree database clones
    Branch(BranchArgs),
    /// Install or execute agent harness hooks
    Hook(HookArgs),
}

#[derive(Debug, Args)]
pub struct BranchArgs {
    #[command(subcommand)]
    pub command: BranchCommand,
}

#[derive(Debug, Subcommand)]
pub enum BranchCommand {
    /// Create a git worktree with isolated DB clone(s) and patched .env*
    Create {
        /// Worktree/branch name
        name: String,
        /// Target worktree directory (defaults to .unwipe/worktrees/<slug>)
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Drop cloned DB(s) and remove a git worktree
    Remove {
        /// Worktree name or path
        name: String,
    },
    /// List active unwipe worktrees and their cloned DBs
    List,
}

#[derive(Debug, Args)]
pub struct HookArgs {
    #[command(subcommand)]
    pub command: HookCommand,
}

#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Install harness hooks safely using the absolute unwipe binary path
    Install {
        /// Target harness
        #[arg(value_enum, default_value_t = InstallTarget::All)]
        target: InstallTarget,
        /// Write Claude Code hooks to .claude/settings.json instead of .claude/settings.local.json
        #[arg(long)]
        shared: bool,
        /// Block risky commands (exit 2) if snapshotting fails
        #[arg(long)]
        strict: bool,
    },
    /// Internal pre-tool hook handler invoked by agent harnesses
    Run {
        /// Harness name
        #[arg(value_enum)]
        harness: Harness,
        /// Exit 2 on failure instead of failing open
        #[arg(long)]
        strict: bool,
    },
    /// Claude Code WorktreeCreate handler
    WorktreeCreate,
    /// Claude Code WorktreeRemove handler
    WorktreeRemove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InstallTarget {
    Claude,
    Gemini,
    Codex,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Harness {
    Claude,
    Gemini,
    Codex,
}

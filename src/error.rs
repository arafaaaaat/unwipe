use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum UnwipeError {
    #[error("unwipe is not initialized in {root}; run `unwipe init` first")]
    NotInitialized { root: PathBuf },

    #[error("another unwipe process is currently running (timed out waiting for {lock_path})")]
    LockTimeout { lock_path: PathBuf },

    #[error("snapshot not found: {query}")]
    SnapshotNotFound { query: String },

    #[error("ambiguous snapshot id '{query}'; matches: {}", matches.join(", "))]
    AmbiguousSnapshotId { query: String, matches: Vec<String> },

    #[error("invalid snapshot id '{id}'")]
    InvalidSnapshotId { id: String },

    #[error("unsafe path in manifest '{path}': {reason}")]
    PathTraversal { path: String, reason: String },

    #[error("no snapshots exist yet")]
    NoSnapshots,

    #[error(
        "refusing remote PostgreSQL host '{host}' (set allow_remote = true in .unwipe/config.toml to override)"
    )]
    RemoteDatabaseBlocked { host: String },

    #[error("git command failed ({cmd}): {stderr}")]
    GitCommandFailed { cmd: String, stderr: String },

    #[error("{reason}")]
    HookBlocked { code: u8, reason: String },

    #[error("{feature} is not implemented in this phase")]
    NotImplemented { feature: &'static str },
}

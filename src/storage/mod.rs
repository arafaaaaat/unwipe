pub mod blobs;
pub mod cow;
pub mod lock;
pub mod stat_cache;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::error::UnwipeError;

pub const UNWIPE_DIR_NAME: &str = ".unwipe";
pub const BLOBS_DIR_NAME: &str = "blobs";
pub const SNAPSHOTS_DIR_NAME: &str = "snapshots";
pub const WORKTREES_DIR_NAME: &str = "worktrees";
pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const INDEX_FILE_NAME: &str = "index.json";
pub const STAT_CACHE_FILE_NAME: &str = "stat_cache.json";
pub const LOCK_FILE_NAME: &str = ".lock";

pub fn unwipe_dir(root: &Path) -> PathBuf {
    root.join(UNWIPE_DIR_NAME)
}

pub fn blobs_dir(unwipe: &Path) -> PathBuf {
    unwipe.join(BLOBS_DIR_NAME)
}

pub fn snapshots_dir(unwipe: &Path) -> PathBuf {
    unwipe.join(SNAPSHOTS_DIR_NAME)
}

pub fn config_path(unwipe: &Path) -> PathBuf {
    unwipe.join(CONFIG_FILE_NAME)
}

pub fn index_path(unwipe: &Path) -> PathBuf {
    unwipe.join(INDEX_FILE_NAME)
}

pub fn stat_cache_path(unwipe: &Path) -> PathBuf {
    unwipe.join(STAT_CACHE_FILE_NAME)
}

pub fn lock_path(unwipe: &Path) -> PathBuf {
    unwipe.join(LOCK_FILE_NAME)
}

/// Verify `.unwipe/config.toml` exists under `canonical_root` before creating directories or locking.
pub fn require_initialized_unwipe(canonical_root: &Path) -> Result<PathBuf> {
    let unwipe = unwipe_dir(canonical_root);
    if !config_path(&unwipe).is_file() {
        return Err(UnwipeError::NotInitialized {
            root: canonical_root.to_path_buf(),
        }
        .into());
    }
    Ok(unwipe)
}

/// Walk `start` and its ancestors looking for an existing `.unwipe/config.toml`, returning the project root.
pub fn find_initialized_root(start: &Path) -> Option<PathBuf> {
    let abs_owned;
    let base = if start.is_relative() {
        abs_owned = std::env::current_dir().ok()?.join(start);
        abs_owned.as_path()
    } else {
        start
    };
    base.ancestors()
        .find(|dir| config_path(&unwipe_dir(dir)).is_file())
        .map(Path::to_path_buf)
}

/// Create a private directory (0700 on Unix) idempotently.
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)
        .with_context(|| format!("failed to create directory {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to set 0700 permissions on {}", path.display()))?;
    }
    Ok(())
}

pub mod blobs;
pub mod cow;
pub mod lock;
pub mod stat_cache;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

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

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_sibling_temp(dest: &Path) -> Result<PathBuf> {
    let parent = dest
        .parent()
        .with_context(|| format!("destination has no parent directory: {}", dest.display()))?;
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".unwipe_tmp_{pid}_{seq}")))
}

/// Write bytes to a sibling temp file, optionally `sync_all`, and atomically rename into `dest`.
pub fn atomic_write_bytes(dest: &Path, bytes: &[u8], sync: bool, mode: Option<u32>) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent directory {}", parent.display()))?;
    }

    let tmp = next_sibling_temp(dest)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode.unwrap_or(0o600) & 0o777);
    }

    let write_res = (|| -> Result<()> {
        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("failed to create temp file {}", tmp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("failed to write temp file {}", tmp.display()))?;
        if sync {
            file.sync_all()
                .with_context(|| format!("failed to sync temp file {}", tmp.display()))?;
        }
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(m & 0o777))
                .with_context(|| format!("failed to set permissions on {}", tmp.display()))?;
        }
        fs::rename(&tmp, dest).with_context(|| {
            format!(
                "failed to atomically rename {} to {}",
                tmp.display(),
                dest.display()
            )
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

/// Copy or reflink `src` into a sibling temp file of `dest`, apply masked Unix permissions, and atomically rename.
pub fn reflink_or_copy_atomic(src: &Path, dest: &Path, mode: Option<u32>) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent directory {}", parent.display()))?;
    }

    let tmp = next_sibling_temp(dest)?;
    let copy_res = (|| -> Result<()> {
        reflink_copy::reflink_or_copy(src, &tmp).with_context(|| {
            format!(
                "failed to reflink/copy {} to {}",
                src.display(),
                tmp.display()
            )
        })?;
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(m & 0o777))
                .with_context(|| format!("failed to set permissions on {}", tmp.display()))?;
        }
        fs::rename(&tmp, dest).with_context(|| {
            format!(
                "failed to atomically rename {} to {}",
                tmp.display(),
                dest.display()
            )
        })?;
        Ok(())
    })();

    if copy_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    copy_res
}

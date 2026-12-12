use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::storage::cow::reflink_or_copy_atomic;
use crate::storage::{blobs_dir, ensure_private_dir};

pub struct BlobStore {
    dir: PathBuf,
}

impl BlobStore {
    pub fn open(unwipe_dir: &Path) -> Result<Self> {
        let dir = blobs_dir(unwipe_dir);
        ensure_private_dir(&dir)?;
        Ok(Self { dir })
    }

    /// Open the blob store without creating directories or modifying permissions (for read-only commands like `diff`).
    pub fn open_readonly(unwipe_dir: &Path) -> Self {
        Self {
            dir: blobs_dir(unwipe_dir),
        }
    }

    pub fn blob_path(&self, hash: &str) -> Result<PathBuf> {
        if !is_valid_blake3_hex(hash) {
            bail!("invalid blake3 blob hash: {hash}");
        }
        Ok(self.dir.join(hash))
    }

    pub fn exists(&self, hash: &str) -> Result<bool> {
        let path = self.blob_path(hash)?;
        Ok(path.is_file())
    }

    /// Hash `src_path` with BLAKE3 and store it atomically in `.unwipe/blobs/<hash>` if missing.
    pub fn store_file(&self, src_path: &Path) -> Result<String> {
        let hash = hash_file_blake3(src_path)?;
        let dest = self.blob_path(&hash)?;
        if !dest.exists() {
            reflink_or_copy_atomic(src_path, &dest, Some(0o600))?;
        }
        Ok(hash)
    }

    /// Delete any blobs not present in `referenced`. Returns count of removed blobs.
    pub fn gc_unreferenced(&self, referenced: &HashSet<String>) -> Result<usize> {
        let mut removed = 0usize;
        if !self.dir.exists() {
            return Ok(0);
        }
        for entry in fs::read_dir(&self.dir)
            .with_context(|| format!("failed to read blobs dir {}", self.dir.display()))?
        {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".unwipe_tmp_") {
                let _ = fs::remove_file(entry.path());
                continue;
            }
            if !referenced.contains(name_str.as_ref()) {
                fs::remove_file(entry.path())
                    .with_context(|| format!("failed to remove blob {}", entry.path().display()))?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

pub fn hash_file_blake3(path: &Path) -> Result<String> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open {} for hashing", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("failed to read {} for hashing", path.display()))?;
        if n == 0 {
            break;
        }
        if let Some(slice) = buf.get(..n) {
            hasher.update(slice);
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

pub fn is_valid_blake3_hex(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

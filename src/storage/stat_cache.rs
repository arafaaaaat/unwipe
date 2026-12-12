use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::storage::cow::atomic_write_bytes;
use crate::storage::stat_cache_path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatEntry {
    pub size: u64,
    pub mtime_ns: i128,
    pub blake3: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StatCache {
    pub entries: BTreeMap<String, StatEntry>,
}

impl StatCache {
    pub fn load(unwipe_dir: &Path) -> Result<Self> {
        let path = stat_cache_path(unwipe_dir);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cache = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        Ok(cache)
    }

    pub fn save(&self, unwipe_dir: &Path) -> Result<()> {
        let path = stat_cache_path(unwipe_dir);
        let json = serde_json::to_vec(self).context("failed to serialize stat cache")?;
        atomic_write_bytes(&path, &json, false, Some(0o600))
    }
}

pub fn metadata_mtime_ns(meta: &Metadata) -> Result<i128> {
    let modified = meta
        .modified()
        .context("failed to read file modification time")?;
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => Ok(i128::try_from(d.as_nanos()).unwrap_or(i128::MAX)),
        Err(err) => {
            let d = err.duration();
            Ok(-i128::try_from(d.as_nanos()).unwrap_or(i128::MAX))
        }
    }
}

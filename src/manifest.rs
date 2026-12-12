use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::error::UnwipeError;
use crate::storage::cow::atomic_write_bytes;
use crate::storage::{ensure_private_dir, index_path, snapshots_dir};

static ID_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FileKind {
    File {
        blake3: String,
        size: u64,
        mode: u32,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    #[serde(flatten)]
    pub kind: FileKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DatabaseSnapshotMeta {
    pub name: String,
    pub kind: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tables: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub id: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub trigger: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    pub files: Vec<FileEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_large_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<DatabaseSnapshotMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSummary {
    pub id: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub trigger: String,
    pub file_count: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub db_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PgBranchClone {
    pub config_name: String,
    pub db_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRecord {
    pub name: String,
    pub slug: String,
    pub path: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pg_clones: Vec<PgBranchClone>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Index {
    pub snapshots: Vec<SnapshotSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub worktrees: BTreeMap<String, WorktreeRecord>,
}

impl Index {
    pub fn load(unwipe: &Path) -> Result<Self> {
        let path = index_path(unwipe);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let idx: Index = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        Ok(idx)
    }

    pub fn save(&self, unwipe: &Path) -> Result<()> {
        let path = index_path(unwipe);
        let bytes = serde_json::to_vec_pretty(self).context("failed to serialize index.json")?;
        atomic_write_bytes(&path, &bytes, true, Some(0o600))
    }

    pub fn resolve_snapshot_id(&self, query: Option<&str>) -> Result<String> {
        let Some(q) = query else {
            return self
                .snapshots
                .last()
                .map(|s| s.id.clone())
                .ok_or_else(|| UnwipeError::NoSnapshots.into());
        };

        if let Some(exact) = self.snapshots.iter().find(|s| s.id == q) {
            return Ok(exact.id.clone());
        }

        let is_4_hex = q.len() == 4 && q.bytes().all(|b| b.is_ascii_hexdigit());
        let q_lower = q.to_ascii_lowercase();

        let matches: Vec<String> = self
            .snapshots
            .iter()
            .filter(|s| {
                s.id.starts_with(q)
                    || (is_4_hex
                        && s.id
                            .rsplit('_')
                            .next()
                            .map(|suf| suf == q_lower)
                            .unwrap_or(false))
            })
            .map(|s| s.id.clone())
            .collect();

        match matches.len() {
            0 => Err(UnwipeError::SnapshotNotFound {
                query: q.to_string(),
            }
            .into()),
            1 => Ok(matches.into_iter().next().unwrap_or_else(|| q.to_string())),
            _ => Err(UnwipeError::AmbiguousSnapshotId {
                query: q.to_string(),
                matches,
            }
            .into()),
        }
    }
}

pub fn generate_snapshot_id(now: DateTime<Utc>) -> String {
    let ts = now.format("%Y%m%dT%H%M%SZ");
    let nanos = now.timestamp_nanos_opt().unwrap_or(0).to_le_bytes();
    let pid = std::process::id().to_le_bytes();
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes();

    let mut hasher = blake3::Hasher::new();
    hasher.update(&nanos);
    hasher.update(&pid);
    hasher.update(&seq);
    let digest = hasher.finalize();
    let bytes = digest.as_bytes();
    let b0 = bytes.first().copied().unwrap_or(0);
    let b1 = bytes.get(1).copied().unwrap_or(0);
    format!("{ts}_{b0:02x}{b1:02x}")
}

pub fn is_valid_snapshot_id(id: &str) -> bool {
    // Expected: YYYYMMDDTHHMMSSZ_<4-hex> (21 bytes)
    if id.len() != 21 {
        return false;
    }
    let Some((ts, hex)) = id.split_once('_') else {
        return false;
    };
    ts.len() == 16
        && ts.ends_with('Z')
        && ts.bytes().enumerate().all(|(i, b)| match i {
            8 => b == b'T',
            15 => b == b'Z',
            _ => b.is_ascii_digit(),
        })
        && hex.len() == 4
        && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn snapshot_dir(unwipe: &Path, id: &str) -> Result<PathBuf> {
    if !is_valid_snapshot_id(id) {
        return Err(UnwipeError::InvalidSnapshotId { id: id.to_string() }.into());
    }
    Ok(snapshots_dir(unwipe).join(id))
}

impl Manifest {
    pub fn load(unwipe: &Path, id: &str) -> Result<Self> {
        let path = snapshot_dir(unwipe, id)?.join("manifest.json");
        if !path.exists() {
            return Err(UnwipeError::SnapshotNotFound {
                query: id.to_string(),
            }
            .into());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let m: Manifest = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        Ok(m)
    }

    pub fn save(&self, unwipe: &Path) -> Result<()> {
        let dir = snapshot_dir(unwipe, &self.id)?;
        ensure_private_dir(&dir)?;
        let path = dir.join("manifest.json");
        let bytes = serde_json::to_vec_pretty(self).context("failed to serialize manifest.json")?;
        atomic_write_bytes(&path, &bytes, true, Some(0o600))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_index(ids: &[&str]) -> Index {
        Index {
            snapshots: ids
                .iter()
                .map(|id| SnapshotSummary {
                    id: (*id).to_string(),
                    created_at: "2026-12-12T12:00:00Z".to_string(),
                    git_branch: Some("main".to_string()),
                    message: None,
                    trigger: "manual".to_string(),
                    file_count: 1,
                    db_summary: String::new(),
                })
                .collect(),
            head: ids.last().map(|s| (*s).to_string()),
            worktrees: BTreeMap::new(),
        }
    }

    #[test]
    fn resolves_exact_prefix_and_suffix() {
        let idx = mk_index(&["20261212T120000Z_a3f9", "20261212T120005Z_b10c"]);
        assert_eq!(
            idx.resolve_snapshot_id(None).unwrap(),
            "20261212T120005Z_b10c"
        );
        assert_eq!(
            idx.resolve_snapshot_id(Some("20261212T120000Z_a3f9"))
                .unwrap(),
            "20261212T120000Z_a3f9"
        );
        assert_eq!(
            idx.resolve_snapshot_id(Some("a3f9")).unwrap(),
            "20261212T120000Z_a3f9"
        );
        assert_eq!(
            idx.resolve_snapshot_id(Some("20261212T120000")).unwrap(),
            "20261212T120000Z_a3f9"
        );
        let err = idx.resolve_snapshot_id(Some("20261212")).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<UnwipeError>(),
            Some(UnwipeError::AmbiguousSnapshotId { .. })
        ));
    }

    #[test]
    fn generates_valid_sortable_id() {
        let id = generate_snapshot_id(Utc::now());
        assert!(is_valid_snapshot_id(&id), "invalid id: {id}");
    }
}

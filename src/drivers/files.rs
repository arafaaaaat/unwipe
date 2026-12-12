use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use chrono::Utc;
use ignore::WalkBuilder;

use crate::config::{Config, is_excluded_rel};
use crate::drivers::postgres::{
    PgDiff, diff_postgres_dbs, prune_postgres_templates, restore_postgres_dbs, snap_postgres_dbs,
    validate_postgres_templates,
};
use crate::drivers::sqlite::{
    SqliteDiff, active_wal_sidecar_dbs, diff_sqlite_dbs, excluded_sqlite_rel_paths,
    restore_sqlite_dbs, snap_sqlite_dbs, validate_sqlite_backups,
};
use crate::error::UnwipeError;
use crate::git::head_info;
use crate::manifest::{
    FileEntry, FileKind, Index, Manifest, SnapshotSummary, generate_snapshot_id, snapshot_dir,
};
use crate::storage::blobs::BlobStore;
use crate::storage::cow::reflink_or_copy_atomic;
use crate::storage::lock::UnwipeLock;
use crate::storage::stat_cache::{StatCache, StatEntry, metadata_mtime_ns};
use crate::storage::{require_initialized_unwipe, snapshots_dir, unwipe_dir};

#[derive(Debug, Clone)]
pub struct SnapOutcome {
    pub manifest: Manifest,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone)]
pub struct UndoOutcome {
    pub target_id: String,
    pub safety_snap_id: Option<String>,
    pub restored_files: usize,
    pub deleted_files: usize,
    pub restored_db_summaries: Vec<String>,
    pub head_drift_warning: Option<String>,
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone, Default)]
pub struct FileDiff {
    pub target_id: String,
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
    pub sqlite_diffs: Vec<SqliteDiff>,
    pub pg_diffs: Vec<PgDiff>,
}

#[derive(Debug, Clone, Default)]
pub struct PruneOutcome {
    pub removed_snapshots: Vec<String>,
    pub kept_snapshots: usize,
    pub removed_blobs: usize,
    pub removed_pg_templates: usize,
}

#[derive(Debug, Clone)]
enum ObservedKind {
    File {
        size: u64,
        mtime_ns: i128,
        mode: u32,
        abs_path: PathBuf,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone)]
struct ObservedEntry {
    rel_path: String,
    kind: ObservedKind,
}

pub(crate) fn normalize_rel_path(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .with_context(|| format!("non-UTF-8 path is unsupported: {}", rel.display()))?;
                if s.contains('\0') {
                    bail!("null byte in path: {}", rel.display());
                }
                parts.push(s);
            }
            _ => bail!("invalid relative path component in {}", rel.display()),
        }
    }
    if parts.is_empty() {
        bail!("empty relative path");
    }
    Ok(parts.join("/"))
}

/// Validate that `rel_path` has no traversal components and no existing ancestor is a symlink escaping `canonical_root`.
pub fn validate_safe_rel_path(canonical_root: &Path, rel_path: &str) -> Result<PathBuf> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err(UnwipeError::PathTraversal {
            path: rel_path.to_string(),
            reason: "empty or contains null byte".to_string(),
        }
        .into());
    }

    let rel = Path::new(rel_path);
    let mut joined = canonical_root.to_path_buf();
    let components: Vec<Component<'_>> = rel.components().collect();
    if components.is_empty() {
        return Err(UnwipeError::PathTraversal {
            path: rel_path.to_string(),
            reason: "empty path".to_string(),
        }
        .into());
    }

    let last_idx = components.len() - 1;
    for (idx, comp) in components.into_iter().enumerate() {
        match comp {
            Component::Normal(seg) => {
                joined.push(seg);
                if idx < last_idx {
                    if let Ok(meta) = fs::symlink_metadata(&joined)
                        && meta.file_type().is_symlink()
                    {
                        return Err(UnwipeError::PathTraversal {
                            path: rel_path.to_string(),
                            reason: format!(
                                "intermediate path component '{}' is a symlink",
                                joined.display()
                            ),
                        }
                        .into());
                    }
                    if joined.exists() {
                        let canon = fs::canonicalize(&joined).with_context(|| {
                            format!("failed to canonicalize {}", joined.display())
                        })?;
                        if !canon.starts_with(canonical_root) {
                            return Err(UnwipeError::PathTraversal {
                                path: rel_path.to_string(),
                                reason: "parent directory escapes project root".to_string(),
                            }
                            .into());
                        }
                    }
                }
            }
            Component::ParentDir => {
                return Err(UnwipeError::PathTraversal {
                    path: rel_path.to_string(),
                    reason: "parent directory traversal ('..') is forbidden".to_string(),
                }
                .into());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(UnwipeError::PathTraversal {
                    path: rel_path.to_string(),
                    reason: "absolute or prefixed path is forbidden".to_string(),
                }
                .into());
            }
            Component::CurDir => {
                return Err(UnwipeError::PathTraversal {
                    path: rel_path.to_string(),
                    reason: "'.' path component is forbidden in manifests".to_string(),
                }
                .into());
            }
        }
    }

    if let Some(parent) = joined.parent()
        && parent.exists()
    {
        let canon_parent = fs::canonicalize(parent)
            .with_context(|| format!("failed to canonicalize parent {}", parent.display()))?;
        if !canon_parent.starts_with(canonical_root) {
            return Err(UnwipeError::PathTraversal {
                path: rel_path.to_string(),
                reason: "resolved parent escapes project root".to_string(),
            }
            .into());
        }
    }

    Ok(joined)
}

fn collect_workspace_entries(
    canonical_root: &Path,
    config: &Config,
) -> Result<BTreeMap<String, ObservedEntry>> {
    let mut entries = BTreeMap::new();
    let exclude = config.files.exclude.clone();
    let excluded_sqlite = excluded_sqlite_rel_paths(config);

    // Pass 1: respect .gitignore while skipping excluded dirs and not following symlinks.
    let walker = WalkBuilder::new(canonical_root)
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .follow_links(false)
        .filter_entry({
            let root = canonical_root.to_path_buf();
            let ex = exclude.clone();
            move |entry| {
                let Ok(rel) = entry.path().strip_prefix(&root) else {
                    return true;
                };
                if rel.as_os_str().is_empty() {
                    return true;
                }
                !is_excluded_rel(rel, &ex)
            }
        })
        .build();

    for res in walker {
        let entry = match res {
            Ok(e) => e,
            Err(_) => continue,
        };
        record_walk_entry(canonical_root, entry.path(), &excluded_sqlite, &mut entries)?;
    }

    // Pass 2: explicitly capture gitignored monorepo config/env files matching include_ignored.
    if !config.files.include_ignored.is_empty() {
        let include_set: HashSet<&str> = config
            .files
            .include_ignored
            .iter()
            .map(String::as_str)
            .collect();
        let env_walker = WalkBuilder::new(canonical_root)
            .hidden(false)
            .git_ignore(false)
            .git_global(false)
            .git_exclude(false)
            .ignore(false)
            .parents(false)
            .follow_links(false)
            .filter_entry({
                let root = canonical_root.to_path_buf();
                move |entry| {
                    let Ok(rel) = entry.path().strip_prefix(&root) else {
                        return true;
                    };
                    if rel.as_os_str().is_empty() {
                        return true;
                    }
                    !is_excluded_rel(rel, &exclude)
                }
            })
            .build();

        for res in env_walker {
            let entry = match res {
                Ok(e) => e,
                Err(_) => continue,
            };
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if include_set.contains(name) {
                record_walk_entry(canonical_root, path, &excluded_sqlite, &mut entries)?;
            }
        }
    }

    Ok(entries)
}

fn record_walk_entry(
    canonical_root: &Path,
    abs_path: &Path,
    excluded_sqlite: &HashSet<String>,
    out: &mut BTreeMap<String, ObservedEntry>,
) -> Result<()> {
    let Ok(rel) = abs_path.strip_prefix(canonical_root) else {
        return Ok(());
    };
    if rel.as_os_str().is_empty() {
        return Ok(());
    }

    let meta = fs::symlink_metadata(abs_path)
        .with_context(|| format!("failed to stat {}", abs_path.display()))?;
    let ft = meta.file_type();
    if ft.is_dir() {
        return Ok(());
    }

    let rel_path = normalize_rel_path(rel)?;
    if excluded_sqlite.contains(&rel_path) || out.contains_key(&rel_path) {
        return Ok(());
    }

    if ft.is_symlink() {
        let target = fs::read_link(abs_path)
            .with_context(|| format!("failed to read symlink {}", abs_path.display()))?;
        out.insert(
            rel_path.clone(),
            ObservedEntry {
                rel_path,
                kind: ObservedKind::Symlink {
                    target: target.to_string_lossy().into_owned(),
                },
            },
        );
    } else if ft.is_file() {
        let size = meta.len();
        let mtime_ns = metadata_mtime_ns(&meta)?;
        let mode = file_mode(&meta);
        out.insert(
            rel_path.clone(),
            ObservedEntry {
                rel_path,
                kind: ObservedKind::File {
                    size,
                    mtime_ns,
                    mode,
                    abs_path: abs_path.to_path_buf(),
                },
            },
        );
    }

    Ok(())
}

fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o644
    }
}

fn cached_hash_if_valid(
    cache: &StatCache,
    blobs: &BlobStore,
    rel_path: &str,
    size: u64,
    mtime_ns: i128,
) -> Result<Option<String>> {
    match cache.entries.get(rel_path) {
        Some(cached)
            if cached.size == size
                && cached.mtime_ns == mtime_ns
                && blobs.exists(&cached.blake3)? =>
        {
            Ok(Some(cached.blake3.clone()))
        }
        _ => Ok(None),
    }
}

/// Create an atomic workspace snapshot while holding `.unwipe/.lock`.
pub fn snap_workspace(root: &Path, message: Option<String>, trigger: &str) -> Result<SnapOutcome> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let unwipe = require_initialized_unwipe(&canonical_root)?;
    let _lock = UnwipeLock::acquire(&unwipe)?;
    snap_workspace_locked(&canonical_root, &unwipe, message, trigger)
}

fn snap_workspace_locked(
    canonical_root: &Path,
    unwipe: &Path,
    message: Option<String>,
    trigger: &str,
) -> Result<SnapOutcome> {
    let start = Instant::now();
    let config = Config::load(unwipe)?;
    let mut index = Index::load(unwipe)?;
    let old_cache = StatCache::load(unwipe)?;
    let mut new_cache = StatCache::default();
    let blobs = BlobStore::open(unwipe)?;

    let max_bytes = config.files.max_file_size_mb.saturating_mul(1024 * 1024);
    let observed = collect_workspace_entries(canonical_root, &config)?;

    let mut files = Vec::with_capacity(observed.len());
    let mut skipped_large_files = Vec::new();

    for entry in observed.into_values() {
        match entry.kind {
            ObservedKind::Symlink { target } => {
                files.push(FileEntry {
                    path: entry.rel_path,
                    kind: FileKind::Symlink { target },
                });
            }
            ObservedKind::File {
                size,
                mtime_ns,
                mode,
                abs_path,
            } => {
                if size > max_bytes {
                    eprintln!(
                        "warning: skipping large file {} ({} bytes > {} MB limit)",
                        entry.rel_path, size, config.files.max_file_size_mb
                    );
                    skipped_large_files.push(entry.rel_path);
                    continue;
                }

                let blake3 = match cached_hash_if_valid(
                    &old_cache,
                    &blobs,
                    &entry.rel_path,
                    size,
                    mtime_ns,
                )? {
                    Some(cached_hash) => cached_hash,
                    None => blobs.store_file(&abs_path)?,
                };

                new_cache.entries.insert(
                    entry.rel_path.clone(),
                    StatEntry {
                        size,
                        mtime_ns,
                        blake3: blake3.clone(),
                    },
                );

                files.push(FileEntry {
                    path: entry.rel_path,
                    kind: FileKind::File { blake3, size, mode },
                });
            }
        }
    }

    let (id, now) = loop {
        let candidate_now = Utc::now();
        let candidate = generate_snapshot_id(candidate_now);
        let exists_on_disk = snapshot_dir(unwipe, &candidate)?.exists();
        let exists_in_index = index.snapshots.iter().any(|s| s.id == candidate);
        if !exists_on_disk && !exists_in_index {
            break (candidate, candidate_now);
        }
    };
    let git = head_info(canonical_root);

    let skip_missing = trigger == "pre-undo";
    let mut db_metas = match snap_sqlite_dbs(canonical_root, unwipe, &id, &config, skip_missing) {
        Ok(metas) => metas,
        Err(err) => {
            if let Ok(dir) = snapshot_dir(unwipe, &id) {
                let _ = fs::remove_dir_all(dir);
            }
            return Err(err);
        }
    };
    let pg_metas = match snap_postgres_dbs(canonical_root, &id, &config, skip_missing) {
        Ok(metas) => metas,
        Err(err) => {
            if let Ok(dir) = snapshot_dir(unwipe, &id) {
                let _ = fs::remove_dir_all(dir);
            }
            return Err(err);
        }
    };
    db_metas.extend(pg_metas);
    let db_summary = db_metas
        .iter()
        .map(|d| d.summary.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    let manifest = Manifest {
        id: id.clone(),
        created_at: now.to_rfc3339(),
        message: message.clone(),
        trigger: trigger.to_string(),
        git_head: git.head_sha,
        git_branch: git.branch.clone(),
        files,
        skipped_large_files,
        databases: db_metas,
    };

    if let Err(err) = manifest.save(unwipe) {
        let _ = prune_postgres_templates(
            canonical_root,
            &config,
            std::slice::from_ref(&manifest),
            &HashSet::new(),
        );
        if let Ok(dir) = snapshot_dir(unwipe, &id) {
            let _ = fs::remove_dir_all(dir);
        }
        return Err(err);
    }

    index.snapshots.push(SnapshotSummary {
        id: id.clone(),
        created_at: manifest.created_at.clone(),
        git_branch: git.branch,
        message,
        trigger: trigger.to_string(),
        file_count: manifest.files.len(),
        db_summary,
    });
    index.head = Some(id.clone());
    if let Err(err) = index.save(unwipe) {
        let _ = prune_postgres_templates(
            canonical_root,
            &config,
            std::slice::from_ref(&manifest),
            &HashSet::new(),
        );
        if let Ok(dir) = snapshot_dir(unwipe, &id) {
            let _ = fs::remove_dir_all(dir);
        }
        return Err(err);
    }
    new_cache.save(unwipe)?;

    Ok(SnapOutcome {
        manifest,
        elapsed_ms: start.elapsed().as_millis(),
    })
}

pub fn list_snapshots(root: &Path) -> Result<Index> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let unwipe = unwipe_dir(&canonical_root);
    let _cfg = Config::load(&unwipe)?;
    Index::load(&unwipe)
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// Restore workspace files to `snap_id` (or latest), saving a `pre-undo` safety snapshot first unless `no_safety_snap` is true.
pub fn undo_workspace(
    root: &Path,
    snap_id: Option<&str>,
    no_safety_snap: bool,
) -> Result<UndoOutcome> {
    let start = Instant::now();
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let unwipe = require_initialized_unwipe(&canonical_root)?;
    let _lock = UnwipeLock::acquire(&unwipe)?;

    let config = Config::load(&unwipe)?;
    let index = Index::load(&unwipe)?;
    let target_id = index.resolve_snapshot_id(snap_id)?;
    let target_manifest = Manifest::load(&unwipe, &target_id)?;
    let blobs = BlobStore::open(&unwipe)?;

    // Validate all target paths and verify required blobs + DB backups BEFORE mutating disk.
    let mut validated_targets = Vec::with_capacity(target_manifest.files.len());
    for entry in &target_manifest.files {
        let dest = validate_safe_rel_path(&canonical_root, &entry.path)?;
        if let FileKind::File { blake3, .. } = &entry.kind
            && !blobs.exists(blake3)?
        {
            bail!(
                "missing blob {} for file '{}' in snapshot {}",
                blake3,
                entry.path,
                target_id
            );
        }
        validated_targets.push((entry, dest));
    }
    validate_sqlite_backups(&unwipe, &target_id, &target_manifest.databases)?;
    validate_postgres_templates(&canonical_root, &config, &target_manifest.databases)?;

    // Warn on git HEAD drift without mutating .git/.
    let current_git = head_info(&canonical_root);
    let head_drift_warning = match (&target_manifest.git_head, &current_git.head_sha) {
        (Some(snap_sha), Some(cur_sha)) if snap_sha != cur_sha => Some(format!(
            "warning: git HEAD moved since snapshot {} ({} -> {}); .git/ was not modified",
            target_id,
            short_sha(snap_sha),
            short_sha(cur_sha)
        )),
        (Some(snap_sha), None) => Some(format!(
            "warning: git HEAD {} no longer resolves; .git/ was not modified",
            short_sha(snap_sha)
        )),
        (None, Some(cur_sha)) => Some(format!(
            "warning: git HEAD is now {} (was unborn/untracked at snapshot {}); .git/ was not modified",
            short_sha(cur_sha),
            target_id
        )),
        _ => None,
    };
    if let Some(warn) = &head_drift_warning {
        eprintln!("{warn}");
    }

    let pre_existing_wal_dbs = active_wal_sidecar_dbs(&canonical_root, &config)?;

    // Commit pre-undo safety snapshot (manifest + index.json) BEFORE mutating any database or file.
    let safety_snap = if no_safety_snap {
        None
    } else {
        let outcome = snap_workspace_locked(
            &canonical_root,
            &unwipe,
            Some(format!("pre-undo before {target_id}")),
            "pre-undo",
        )?;
        Some(outcome.manifest)
    };
    let safety_snap_id = safety_snap.as_ref().map(|m| m.id.clone());
    let safety_err = |step: &str, err: anyhow::Error| -> anyhow::Error {
        match &safety_snap_id {
            Some(sid) => err.context(format!(
                "{step} failed (pre-undo safety snapshot '{sid}' is saved; run `unwipe undo {sid}` to recover)"
            )),
            None => err.context(format!("{step} failed (no pre-undo safety snapshot)")),
        }
    };

    // Restore PostgreSQL first, then SQLite, then workspace files so external DB failures never leave files half-reverted.
    let mut restored_db_summaries =
        restore_postgres_dbs(&canonical_root, &config, &target_manifest.databases)
            .map_err(|e| safety_err("PostgreSQL restore", e))?;
    let sqlite_summaries = restore_sqlite_dbs(
        &canonical_root,
        &unwipe,
        &target_id,
        &config,
        &target_manifest.databases,
        &pre_existing_wal_dbs,
    )
    .map_err(|e| safety_err("SQLite restore", e))?;
    restored_db_summaries.extend(sqlite_summaries);

    let (restored_files, deleted_files, new_cache) = (|| -> Result<(usize, usize, StatCache)> {
        let target_set: HashSet<&str> = target_manifest
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        let skipped_set: HashSet<&str> = target_manifest
            .skipped_large_files
            .iter()
            .map(String::as_str)
            .collect();

        // Remove files created after the target snapshot (preserving excluded and skipped_large_files).
        let current_rel_paths: Vec<String> = match &safety_snap {
            Some(m) => m
                .files
                .iter()
                .map(|f| f.path.clone())
                .chain(m.skipped_large_files.iter().cloned())
                .collect(),
            None => collect_workspace_entries(&canonical_root, &config)?
                .into_keys()
                .collect(),
        };
        let mut deleted_files = 0usize;
        for rel_path in &current_rel_paths {
            if !target_set.contains(rel_path.as_str()) && !skipped_set.contains(rel_path.as_str()) {
                let safe_path = validate_safe_rel_path(&canonical_root, rel_path)?;
                if let Ok(meta) = fs::symlink_metadata(&safe_path)
                    && !meta.file_type().is_dir()
                {
                    fs::remove_file(&safe_path).with_context(|| {
                        format!("failed to remove added file {}", safe_path.display())
                    })?;
                    prune_empty_ancestors(&canonical_root, safe_path.parent());
                    deleted_files += 1;
                }
            }
        }

        // Build a lookup from safety snapshot so unchanged files can skip redundant copies.
        let pre_undo_map: BTreeMap<&str, &FileKind> = safety_snap
            .as_ref()
            .map(|m| m.files.iter().map(|f| (f.path.as_str(), &f.kind)).collect())
            .unwrap_or_default();

        let mut new_cache = StatCache::load(&unwipe)?;
        let mut restored_files = 0usize;

        for (entry, _) in validated_targets {
            // Re-validate in case a sibling entry restored a symlink or parent directory changed.
            let dest = validate_safe_rel_path(&canonical_root, &entry.path)?;

            let unchanged = pre_undo_map
                .get(entry.path.as_str())
                .is_some_and(|cur_kind| *cur_kind == &entry.kind);
            if unchanged && fs::symlink_metadata(&dest).is_ok() {
                continue;
            }

            if let Ok(meta) = fs::symlink_metadata(&dest)
                && meta.file_type().is_dir()
            {
                fs::remove_dir_all(&dest)
                    .with_context(|| format!("failed to replace directory {}", dest.display()))?;
            }

            match &entry.kind {
                FileKind::File { blake3, size, mode } => {
                    if let Ok(meta) = fs::symlink_metadata(&dest)
                        && meta.file_type().is_symlink()
                    {
                        fs::remove_file(&dest)?;
                    }
                    let blob = blobs.blob_path(blake3)?;
                    reflink_or_copy_atomic(&blob, &dest, Some(*mode & 0o777))?;
                    if let Ok(meta) = fs::symlink_metadata(&dest)
                        && let Ok(mtime_ns) = metadata_mtime_ns(&meta)
                    {
                        new_cache.entries.insert(
                            entry.path.clone(),
                            StatEntry {
                                size: *size,
                                mtime_ns,
                                blake3: blake3.clone(),
                            },
                        );
                    }
                    restored_files += 1;
                }
                FileKind::Symlink { target } => {
                    if let Ok(meta) = fs::symlink_metadata(&dest)
                        && !meta.file_type().is_dir()
                    {
                        fs::remove_file(&dest)?;
                    }
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent).with_context(|| {
                            format!("failed to create parent directory {}", parent.display())
                        })?;
                    }
                    create_symlink(target, &dest)?;
                    new_cache.entries.remove(&entry.path);
                    restored_files += 1;
                }
            }
        }

        // Drop deleted entries from stat cache.
        for rel_path in &current_rel_paths {
            if !target_set.contains(rel_path.as_str()) {
                new_cache.entries.remove(rel_path);
            }
        }

        Ok((restored_files, deleted_files, new_cache))
    })()
    .map_err(|e| safety_err("workspace file restore", e))?;

    let mut updated_index = Index::load(&unwipe)?;
    updated_index.head = Some(target_id.clone());
    updated_index.save(&unwipe)?;
    new_cache.save(&unwipe)?;

    Ok(UndoOutcome {
        target_id,
        safety_snap_id,
        restored_files,
        deleted_files,
        restored_db_summaries,
        head_drift_warning,
        elapsed_ms: start.elapsed().as_millis(),
    })
}

fn prune_empty_ancestors(canonical_root: &Path, mut dir: Option<&Path>) {
    while let Some(d) = dir {
        if d == canonical_root || !d.starts_with(canonical_root) {
            break;
        }
        if fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

#[cfg(unix)]
fn create_symlink(target: &str, dest: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, dest)
        .with_context(|| format!("failed to create symlink {}", dest.display()))
}

#[cfg(windows)]
fn create_symlink(target: &str, dest: &Path) -> Result<()> {
    std::os::windows::fs::symlink_file(target, dest)
        .with_context(|| format!("failed to create symlink {}", dest.display()))
}

/// Compare current workspace files against `snap_id` (or latest).
pub fn diff_workspace(root: &Path, snap_id: Option<&str>) -> Result<FileDiff> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let unwipe = unwipe_dir(&canonical_root);
    let config = Config::load(&unwipe)?;
    let index = Index::load(&unwipe)?;
    let target_id = index.resolve_snapshot_id(snap_id)?;
    let manifest = Manifest::load(&unwipe, &target_id)?;
    let stat_cache = StatCache::load(&unwipe)?;
    let blobs = BlobStore::open_readonly(&unwipe);

    let max_bytes = config.files.max_file_size_mb.saturating_mul(1024 * 1024);
    let observed = collect_workspace_entries(&canonical_root, &config)?;

    let manifest_map: BTreeMap<&str, &FileKind> = manifest
        .files
        .iter()
        .map(|f| (f.path.as_str(), &f.kind))
        .collect();
    let skipped_set: HashSet<&str> = manifest
        .skipped_large_files
        .iter()
        .map(String::as_str)
        .collect();

    let mut diff = FileDiff {
        target_id,
        ..Default::default()
    };

    for (rel_path, obs) in &observed {
        if skipped_set.contains(rel_path.as_str()) {
            continue;
        }
        match manifest_map.get(rel_path.as_str()) {
            None => {
                if let ObservedKind::File { size, .. } = obs.kind
                    && size > max_bytes
                {
                    continue;
                }
                diff.added.push(rel_path.clone());
            }
            Some(expected_kind) => {
                let changed = match (&obs.kind, expected_kind) {
                    (
                        ObservedKind::Symlink { target: cur_t },
                        FileKind::Symlink { target: exp_t },
                    ) => cur_t != exp_t,
                    (
                        ObservedKind::File {
                            size,
                            mtime_ns,
                            mode,
                            abs_path,
                        },
                        FileKind::File {
                            blake3: exp_hash,
                            size: exp_size,
                            mode: exp_mode,
                        },
                    ) => {
                        if size != exp_size || mode != exp_mode {
                            true
                        } else {
                            let cur_hash = match cached_hash_if_valid(
                                &stat_cache,
                                &blobs,
                                rel_path,
                                *size,
                                *mtime_ns,
                            )? {
                                Some(cached_hash) => cached_hash,
                                None => crate::storage::blobs::hash_file_blake3(abs_path)?,
                            };
                            &cur_hash != exp_hash
                        }
                    }
                    _ => true,
                };
                if changed {
                    diff.modified.push(rel_path.clone());
                }
            }
        }
    }

    for rel_path in manifest_map.keys() {
        if !observed.contains_key(*rel_path) {
            diff.deleted.push((*rel_path).to_string());
        }
    }

    diff.sqlite_diffs = diff_sqlite_dbs(&canonical_root, &config, &manifest.databases)?;
    diff.pg_diffs = diff_postgres_dbs(&canonical_root, &config, &manifest.databases)?;

    Ok(diff)
}

/// Prune snapshots beyond the newest `keep` entries and garbage-collect unreferenced blobs.
pub fn prune_snapshots(root: &Path, keep: usize) -> Result<PruneOutcome> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let unwipe = require_initialized_unwipe(&canonical_root)?;
    let _lock = UnwipeLock::acquire(&unwipe)?;

    let cfg = Config::load(&unwipe)?;
    let mut index = Index::load(&unwipe)?;
    let total = index.snapshots.len();

    let drop_count = total.saturating_sub(keep);

    // Collect referenced hashes and Postgres templates from surviving manifests BEFORE mutating anything.
    let mut referenced = HashSet::new();
    let mut kept_templates = HashSet::new();
    if let Some(kept) = index.snapshots.get(drop_count..) {
        for summary in kept {
            let m = Manifest::load(&unwipe, &summary.id)?;
            for f in m.files {
                if let FileKind::File { blake3, .. } = f.kind {
                    referenced.insert(blake3);
                }
            }
            for db in m.databases {
                if db.kind == "postgres"
                    && let Some(tmpl) = db.artifact
                {
                    kept_templates.insert(tmpl);
                }
            }
        }
    }

    let mut pruned_manifests = Vec::new();
    if drop_count > 0
        && let Some(to_drop) = index.snapshots.get(..drop_count)
    {
        for summary in to_drop {
            if let Ok(m) = Manifest::load(&unwipe, &summary.id) {
                pruned_manifests.push(m);
            }
        }
    }
    let removed_pg_templates =
        prune_postgres_templates(&canonical_root, &cfg, &pruned_manifests, &kept_templates)?;

    let mut removed_snapshots = Vec::new();
    if drop_count > 0 {
        let drained: Vec<_> = index.snapshots.drain(..drop_count).collect();
        for summary in drained {
            if let Ok(dir) = snapshot_dir(&unwipe, &summary.id)
                && dir.exists()
            {
                fs::remove_dir_all(&dir).with_context(|| {
                    format!("failed to remove pruned snapshot {}", dir.display())
                })?;
            }
            removed_snapshots.push(summary.id);
        }
    }

    if let Some(head_id) = &index.head
        && !index.snapshots.iter().any(|s| &s.id == head_id)
    {
        index.head = index.snapshots.last().map(|s| s.id.clone());
    }
    index.save(&unwipe)?;

    // Also remove any orphaned snapshot directories not present in index.json.
    let snaps_dir = snapshots_dir(&unwipe);
    if snaps_dir.exists() {
        let live_ids: HashSet<&str> = index.snapshots.iter().map(|s| s.id.as_str()).collect();
        for entry in fs::read_dir(&snaps_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !live_ids.contains(name_str.as_ref()) && entry.file_type()?.is_dir() {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    let blobs = BlobStore::open(&unwipe)?;
    let removed_blobs = blobs.gc_unreferenced(&referenced)?;

    Ok(PruneOutcome {
        removed_snapshots,
        kept_snapshots: index.snapshots.len(),
        removed_blobs,
        removed_pg_templates,
    })
}

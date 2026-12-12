use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rusqlite::backup::Backup;
use rusqlite::{Connection, ErrorCode, OpenFlags};

use crate::config::{Config, DatabaseConfig};
use crate::drivers::files::validate_safe_rel_path;
use crate::manifest::{DatabaseSnapshotMeta, snapshot_dir};
use crate::storage::cow::reflink_or_copy_atomic;
use crate::storage::ensure_private_dir;

const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);
const BACKUP_PAGES_PER_STEP: i32 = 256;
const BACKUP_STEP_PAUSE: Duration = Duration::from_millis(5);
const SHARING_RETRY_ATTEMPTS: usize = 5;
const SHARING_RETRY_BACKOFF: Duration = Duration::from_millis(50);

static SQLITE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteDiff {
    pub name: String,
    pub added_tables: Vec<(String, u64)>,
    pub dropped_tables: Vec<(String, u64)>,
    pub changed_tables: Vec<(String, u64, u64)>,
}

impl SqliteDiff {
    pub fn is_empty(&self) -> bool {
        self.added_tables.is_empty()
            && self.dropped_tables.is_empty()
            && self.changed_tables.is_empty()
    }
}

pub(crate) fn diff_table_maps(
    name: &str,
    snap_tables: &BTreeMap<String, u64>,
    live_tables: &BTreeMap<String, u64>,
) -> SqliteDiff {
    let mut added_tables = Vec::new();
    let mut dropped_tables = Vec::new();
    let mut changed_tables = Vec::new();

    for (table, old_rows) in snap_tables {
        match live_tables.get(table) {
            None => dropped_tables.push((table.clone(), *old_rows)),
            Some(new_rows) if new_rows != old_rows => {
                changed_tables.push((table.clone(), *old_rows, *new_rows));
            }
            Some(_) => {}
        }
    }
    for (table, new_rows) in live_tables {
        if !snap_tables.contains_key(table) {
            added_tables.push((table.clone(), *new_rows));
        }
    }

    SqliteDiff {
        name: name.to_string(),
        added_tables,
        dropped_tables,
        changed_tables,
    }
}

/// Normalize a configured SQLite path (e.g. `./prisma/dev.db` -> `prisma/dev.db`).
pub fn normalize_config_sqlite_rel(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    trimmed.strip_prefix("./").unwrap_or(&trimmed).to_string()
}

/// Return all relative paths managed by configured SQLite databases (plus `-wal`, `-shm`, `-journal` sidecars)
/// so the file driver does not raw-copy or overwrite live database files.
pub fn excluded_sqlite_rel_paths(config: &Config) -> HashSet<String> {
    let mut set = HashSet::new();
    for db in &config.databases {
        if let DatabaseConfig::Sqlite { path, .. } = db {
            let rel = normalize_config_sqlite_rel(path);
            set.insert(format!("{rel}-wal"));
            set.insert(format!("{rel}-shm"));
            set.insert(format!("{rel}-journal"));
            set.insert(rel);
        }
    }
    set
}

/// Double-quote a SQLite identifier, escaping internal `"` as `""`.
pub fn quote_sqlite_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn validate_db_artifact_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
    {
        bail!("invalid SQLite database name '{name}'");
    }
    Ok(())
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut s = OsString::from(db_path.as_os_str());
    s.push(suffix);
    PathBuf::from(s)
}

fn open_sqlite_source(path: &Path) -> Result<Connection> {
    let rw_flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match Connection::open_with_flags(path, rw_flags) {
        Ok(c) => c,
        Err(rw_err) => {
            let os_perm_denied = matches!(
                OpenOptions::new().write(true).open(path),
                Err(io_err) if io_err.kind() == ErrorKind::PermissionDenied
            );
            let sqlite_perm_code = matches!(
                rw_err,
                rusqlite::Error::SqliteFailure(ffi, _)
                    if matches!(ffi.code, ErrorCode::PermissionDenied | ErrorCode::ReadOnly)
            );
            if path.exists() && (os_perm_denied || sqlite_perm_code) {
                let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                Connection::open_with_flags(path, ro_flags).with_context(|| {
                    format!("failed to open SQLite DB {} read-only", path.display())
                })?
            } else {
                return Err(rw_err).with_context(|| {
                    format!("failed to open SQLite DB {} read-write", path.display())
                });
            }
        }
    };

    conn.busy_timeout(BUSY_TIMEOUT).with_context(|| {
        format!(
            "failed to set 5000ms busy_timeout on SQLite DB {}",
            path.display()
        )
    })?;
    Ok(conn)
}

fn open_sqlite_for_diff(path: &Path) -> Result<Connection> {
    let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    match Connection::open_with_flags(path, ro_flags) {
        Ok(conn) => {
            conn.busy_timeout(BUSY_TIMEOUT).with_context(|| {
                format!(
                    "failed to set 5000ms busy_timeout on SQLite DB {}",
                    path.display()
                )
            })?;
            Ok(conn)
        }
        Err(_) => open_sqlite_source(path),
    }
}

/// Introspect user tables and exact row counts from an open SQLite connection.
pub fn introspect_connection(conn: &Connection) -> Result<BTreeMap<String, u64>> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .context("failed to query sqlite_master")?;

    let table_names: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .context("failed to read sqlite_master rows")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to collect SQLite table names")?;

    let mut counts = BTreeMap::new();
    for table in table_names {
        let sql = format!("SELECT COUNT(*) FROM {}", quote_sqlite_ident(&table));
        let count: i64 = conn
            .query_row(&sql, [], |row| row.get(0))
            .with_context(|| format!("failed to count rows in SQLite table '{table}'"))?;
        counts.insert(table, u64::try_from(count).unwrap_or(0));
    }
    Ok(counts)
}

fn summarize_tables(name: &str, tables: &BTreeMap<String, u64>) -> String {
    let total_rows: u64 = tables.values().sum();
    format!(
        "sqlite({name}: {} {}, {total_rows} rows)",
        tables.len(),
        if tables.len() == 1 { "table" } else { "tables" }
    )
}

fn backup_conn_to_file(
    src_conn: &Connection,
    src_path: &Path,
    dest_path: &Path,
    unix_mode: u32,
) -> Result<()> {
    let parent = dest_path.parent().with_context(|| {
        format!(
            "SQLite backup destination has no parent: {}",
            dest_path.display()
        )
    })?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;
    let seq = SQLITE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".unwipe_tmp_{}_{}", std::process::id(), seq));

    let backup_res = (|| -> Result<()> {
        let mut dst_conn = Connection::open(&tmp_path)
            .with_context(|| format!("failed to create SQLite backup {}", tmp_path.display()))?;
        let backup = Backup::new(src_conn, &mut dst_conn).with_context(|| {
            format!(
                "failed to initialize SQLite backup for {}",
                src_path.display()
            )
        })?;
        backup
            .run_to_completion(BACKUP_PAGES_PER_STEP, BACKUP_STEP_PAUSE, None)
            .with_context(|| format!("SQLite backup failed for {}", src_path.display()))?;
        drop(backup);
        dst_conn.close().map_err(|(_, e)| e).with_context(|| {
            format!(
                "failed to close SQLite backup connection {}",
                tmp_path.display()
            )
        })?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(unix_mode & 0o777))
                .with_context(|| format!("failed to set permissions on {}", tmp_path.display()))?;
        }
        #[cfg(not(unix))]
        let _ = unix_mode;

        fs::rename(&tmp_path, dest_path).with_context(|| {
            format!(
                "failed to atomically rename {} to {}",
                tmp_path.display(),
                dest_path.display()
            )
        })?;
        Ok(())
    })();

    if let Err(err) = backup_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Clone a live SQLite database into `dest_path` using WAL-safe `rusqlite::backup::Backup`.
pub fn clone_sqlite_db(src_path: &Path, dest_path: &Path) -> Result<()> {
    let src_conn = open_sqlite_source(src_path)?;
    backup_conn_to_file(&src_conn, src_path, dest_path, 0o644)
}

/// Snapshot all configured SQLite databases into `.unwipe/snapshots/<snap_id>/sqlite/<name>.db`.
pub fn snap_sqlite_dbs(
    canonical_root: &Path,
    unwipe: &Path,
    snap_id: &str,
    config: &Config,
    skip_missing: bool,
) -> Result<Vec<DatabaseSnapshotMeta>> {
    let sqlite_dbs: Vec<(&str, &str)> = config
        .databases
        .iter()
        .filter_map(|db| match db {
            DatabaseConfig::Sqlite { name, path } => Some((name.as_str(), path.as_str())),
            DatabaseConfig::Postgres { .. } => None,
        })
        .collect();

    if sqlite_dbs.is_empty() {
        return Ok(Vec::new());
    }

    let sqlite_dir = snapshot_dir(unwipe, snap_id)?.join("sqlite");
    ensure_private_dir(&sqlite_dir)?;

    let mut metas = Vec::with_capacity(sqlite_dbs.len());
    for (name, raw_rel) in sqlite_dbs {
        validate_db_artifact_name(name)?;
        let rel = normalize_config_sqlite_rel(raw_rel);
        let src_path = validate_safe_rel_path(canonical_root, &rel)?;
        if !src_path.exists() {
            if skip_missing {
                continue;
            }
            bail!(
                "configured SQLite database '{}' does not exist at {}",
                name,
                src_path.display()
            );
        }

        let src_conn = open_sqlite_source(&src_path)?;
        let tables = introspect_connection(&src_conn)?;

        let artifact_rel = format!("sqlite/{name}.db");
        let dest_path = sqlite_dir.join(format!("{name}.db"));
        backup_conn_to_file(&src_conn, &src_path, &dest_path, 0o600)?;

        let summary = summarize_tables(name, &tables);
        metas.push(DatabaseSnapshotMeta {
            name: name.to_string(),
            kind: "sqlite".to_string(),
            summary,
            artifact: Some(artifact_rel),
            tables,
        });
    }

    Ok(metas)
}

fn is_sharing_violation(err: &anyhow::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.raw_os_error())
            == Some(ERROR_SHARING_VIOLATION)
    })
}

fn restore_file_with_sharing_retry(src: &Path, dest: &Path) -> Result<()> {
    let mut attempt = 0usize;
    loop {
        match reflink_or_copy_atomic(src, dest, Some(0o644)) {
            Ok(()) => return Ok(()),
            Err(err) if is_sharing_violation(&err) && attempt < SHARING_RETRY_ATTEMPTS => {
                attempt += 1;
                thread::sleep(SHARING_RETRY_BACKOFF);
            }
            Err(err) if is_sharing_violation(&err) => {
                return Err(err).with_context(|| {
                    format!(
                        "SQLite database {} is locked by another process (sharing violation after {} retries); close active connections and retry",
                        dest.display(),
                        SHARING_RETRY_ATTEMPTS
                    )
                });
            }
            Err(err) => return Err(err),
        }
    }
}

fn find_sqlite_rel_path(config: &Config, name: &str) -> Option<String> {
    config.databases.iter().find_map(|db| match db {
        DatabaseConfig::Sqlite {
            name: db_name,
            path,
        } if db_name == name => Some(normalize_config_sqlite_rel(path)),
        _ => None,
    })
}

fn resolve_backup_path(snap_dir: &Path, meta: &DatabaseSnapshotMeta) -> Result<PathBuf> {
    validate_db_artifact_name(&meta.name)?;
    match &meta.artifact {
        Some(art) => validate_safe_rel_path(snap_dir, &normalize_config_sqlite_rel(art)),
        None => Ok(snap_dir.join("sqlite").join(format!("{}.db", meta.name))),
    }
}

/// Verify that all SQLite backup files referenced by `manifest` exist before mutating the workspace.
pub fn validate_sqlite_backups(
    unwipe: &Path,
    snap_id: &str,
    manifest_dbs: &[DatabaseSnapshotMeta],
) -> Result<()> {
    let snap_dir = snapshot_dir(unwipe, snap_id)?;
    for meta in manifest_dbs {
        if meta.kind != "sqlite" {
            continue;
        }
        let backup_path = resolve_backup_path(&snap_dir, meta)?;
        if !backup_path.is_file() {
            bail!(
                "missing SQLite backup '{}' for database '{}' in snapshot {}",
                backup_path.display(),
                meta.name,
                snap_id
            );
        }
    }
    Ok(())
}

/// Return names of configured SQLite databases that currently have `-wal` or `-shm` sidecars on disk.
pub fn active_wal_sidecar_dbs(canonical_root: &Path, config: &Config) -> Result<HashSet<String>> {
    let mut active = HashSet::new();
    for db in &config.databases {
        if let DatabaseConfig::Sqlite { name, path } = db {
            let rel = normalize_config_sqlite_rel(path);
            let dest_path = validate_safe_rel_path(canonical_root, &rel)?;
            if sidecar_path(&dest_path, "-wal").exists()
                || sidecar_path(&dest_path, "-shm").exists()
            {
                active.insert(name.clone());
            }
        }
    }
    Ok(active)
}

/// Restore SQLite databases recorded in `manifest_dbs` atomically, clearing stale `-wal`/`-shm` sidecars.
pub fn restore_sqlite_dbs(
    canonical_root: &Path,
    unwipe: &Path,
    snap_id: &str,
    config: &Config,
    manifest_dbs: &[DatabaseSnapshotMeta],
    pre_existing_wal_dbs: &HashSet<String>,
) -> Result<Vec<String>> {
    let snap_dir = snapshot_dir(unwipe, snap_id)?;
    let mut restored_summaries = Vec::new();

    for meta in manifest_dbs {
        if meta.kind != "sqlite" {
            continue;
        }
        let Some(rel) = find_sqlite_rel_path(config, &meta.name) else {
            continue;
        };

        let dest_path = validate_safe_rel_path(canonical_root, &rel)?;
        let backup_path = resolve_backup_path(&snap_dir, meta)?;

        let wal = sidecar_path(&dest_path, "-wal");
        let shm = sidecar_path(&dest_path, "-shm");
        let had_wal_or_shm =
            wal.exists() || shm.exists() || pre_existing_wal_dbs.contains(&meta.name);

        if wal.exists() {
            fs::remove_file(&wal)
                .with_context(|| format!("failed to remove stale WAL sidecar {}", wal.display()))?;
        }
        if shm.exists() {
            fs::remove_file(&shm)
                .with_context(|| format!("failed to remove stale SHM sidecar {}", shm.display()))?;
        }

        restore_file_with_sharing_retry(&backup_path, &dest_path)?;

        #[cfg(unix)]
        if had_wal_or_shm {
            eprintln!(
                "note: removed active SQLite WAL/SHM sidecars for {}; restart any running dev server holding an open file descriptor to the old inode",
                rel
            );
        }
        #[cfg(not(unix))]
        let _ = had_wal_or_shm;

        restored_summaries.push(meta.summary.clone());
    }

    Ok(restored_summaries)
}

/// Compute table and row-count deltas between snapshot metadata and live SQLite databases.
pub fn diff_sqlite_dbs(
    canonical_root: &Path,
    config: &Config,
    manifest_dbs: &[DatabaseSnapshotMeta],
) -> Result<Vec<SqliteDiff>> {
    let mut diffs = Vec::new();

    for meta in manifest_dbs {
        if meta.kind != "sqlite" {
            continue;
        }
        let Some(rel) = find_sqlite_rel_path(config, &meta.name) else {
            continue;
        };

        let live_path = validate_safe_rel_path(canonical_root, &rel)?;
        let live_tables = if live_path.exists() {
            let conn = open_sqlite_for_diff(&live_path)?;
            introspect_connection(&conn)?
        } else {
            BTreeMap::new()
        };

        diffs.push(diff_table_maps(&meta.name, &meta.tables, &live_tables));
    }

    Ok(diffs)
}

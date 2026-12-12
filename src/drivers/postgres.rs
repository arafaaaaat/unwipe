use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::future::Future;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::runtime::Builder;
use tokio_postgres::{Client, NoTls};

use crate::config::{Config, DatabaseConfig, find_env_var_in_content};
use crate::drivers::files::validate_safe_rel_path;
use crate::drivers::pg_url::{
    PgTarget, parse_and_validate_pg_url, parse_pg_major_version_num, quote_pg_ident,
    quote_pg_qualified, sanitize_pg_db_name, validate_and_quote_generated_db,
};
use crate::drivers::sqlite::SqliteDiff;
use crate::manifest::{DatabaseSnapshotMeta, Manifest};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TERMINATE_TIMEOUT: Duration = Duration::from_millis(2000);
const TERMINATE_POLL_INTERVAL: Duration = Duration::from_millis(25);
const EXACT_COUNT_THRESHOLD: u64 = 100_000;

pub type PgDiff = SqliteDiff;

fn run_async<F, T>(fut: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send,
    T: Send,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|s| {
            let handle = s.spawn(move || -> Result<T> {
                let rt = Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("failed to initialize tokio runtime for PostgreSQL")?;
                rt.block_on(fut)
            });
            match handle.join() {
                Ok(res) => res,
                Err(_) => bail!("PostgreSQL worker thread panicked"),
            }
        })
    } else {
        let rt = Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to initialize tokio runtime for PostgreSQL")?;
        rt.block_on(fut)
    }
}

fn maintenance_db_for(target_db: &str) -> &'static str {
    if target_db == "postgres" {
        "template1"
    } else {
        "postgres"
    }
}

fn validate_target_db_name(db: &str) -> Result<()> {
    if db.is_empty() || db.contains('\0') || db.len() > 63 {
        bail!("invalid target PostgreSQL database name");
    }
    Ok(())
}

pub fn resolve_pg_target(
    canonical_root: &Path,
    name: &str,
    url_envs: &[String],
    env_file: Option<&str>,
    mode: &str,
    allow_remote: bool,
) -> Result<PgTarget> {
    if mode != "template_db" {
        // shortcut: only template_db is implemented in v0.1; docker_cow is deferred to v0.2 per PLAN.md.
        bail!(
            "unsupported PostgreSQL snapshot mode '{mode}' (only 'template_db' is supported in v0.1)"
        );
    }

    let mut raw_url: Option<String> = None;

    if let Some(rel) = env_file {
        let normalized = rel.trim().replace('\\', "/");
        let rel_clean = normalized.strip_prefix("./").unwrap_or(&normalized);
        let env_path = validate_safe_rel_path(canonical_root, rel_clean)?;
        if env_path.is_file() {
            let content = fs::read_to_string(&env_path)
                .with_context(|| format!("failed to read {}", env_path.display()))?;
            for key in url_envs {
                if let Some(val) = find_env_var_in_content(&content, key) {
                    raw_url = Some(val);
                    break;
                }
            }
        }
    }

    if raw_url.is_none() {
        for key in url_envs {
            if let Ok(val) = std::env::var(key)
                && !val.trim().is_empty()
            {
                raw_url = Some(val);
                break;
            }
        }
    }

    let raw = raw_url.with_context(|| {
        format!(
            "PostgreSQL URL not found in env vars [{}] for database '{}'",
            url_envs.join(", "),
            name
        )
    })?;

    parse_and_validate_pg_url(&raw, allow_remote)
}

fn find_pg_target_in_config(
    canonical_root: &Path,
    config: &Config,
    db_name: &str,
) -> Result<Option<PgTarget>> {
    for db in &config.databases {
        if let DatabaseConfig::Postgres {
            name,
            url_envs,
            env_file,
            mode,
            allow_remote,
        } = db
            && name == db_name
        {
            let target = resolve_pg_target(
                canonical_root,
                name,
                url_envs,
                env_file.as_deref(),
                mode,
                *allow_remote,
            )?;
            return Ok(Some(target));
        }
    }
    Ok(None)
}

async fn connect_pg(target: &PgTarget, db_override: Option<&str>) -> Result<Client> {
    let conn_str = target.to_tokio_postgres_conn_str(db_override)?;
    let redacted = target.redacted_url();

    let (client, connection) =
        tokio::time::timeout(CONNECT_TIMEOUT, tokio_postgres::connect(&conn_str, NoTls))
            .await
            .with_context(|| format!("timed out connecting to PostgreSQL {redacted}"))?
            .with_context(|| format!("failed to connect to PostgreSQL {redacted}"))?;

    tokio::spawn(async move {
        let _ = connection.await;
    });

    Ok(client)
}

async fn detect_pg_version_num(client: &Client) -> Result<u32> {
    let row = client
        .query_one("SHOW server_version_num", &[])
        .await
        .context("failed to query PostgreSQL server_version_num")?;
    let raw: String = row.get(0);
    parse_pg_major_version_num(&raw)
}

fn build_create_template_sql(
    new_db_quoted: &str,
    template_quoted: &str,
    version_num: u32,
) -> String {
    if version_num >= 150_000 {
        format!(
            "CREATE DATABASE {new_db_quoted} WITH TEMPLATE {template_quoted} STRATEGY FILE_COPY"
        )
    } else {
        format!("CREATE DATABASE {new_db_quoted} WITH TEMPLATE {template_quoted}")
    }
}

async fn db_exists(maint: &Client, db_name: &str) -> Result<bool> {
    let row = maint
        .query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&db_name])
        .await
        .with_context(|| format!("failed to check pg_database for '{db_name}'"))?;
    Ok(row.is_some())
}

/// Terminate all other active sessions on `db_name` and poll `pg_stat_activity` every 25ms up to `timeout`.
pub async fn terminate_and_wait(client: &Client, db_name: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        client
            .execute(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
                &[&db_name],
            )
            .await
            .with_context(|| format!("failed to terminate sessions on PostgreSQL database '{db_name}'"))?;

        let active_rows = client
            .query(
                "SELECT COALESCE(application_name, '') FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()",
                &[&db_name],
            )
            .await
            .with_context(|| format!("failed to poll pg_stat_activity for '{db_name}'"))?;

        if active_rows.is_empty() {
            return Ok(());
        }

        if Instant::now() >= deadline {
            let apps: Vec<String> = active_rows
                .iter()
                .map(|r| {
                    let s: String = r.get(0);
                    if s.is_empty() {
                        "<unnamed>".to_string()
                    } else {
                        s
                    }
                })
                .collect();
            bail!(
                "timed out after {}ms terminating connections to PostgreSQL database '{}' (active application_name(s): {})",
                timeout.as_millis(),
                db_name,
                apps.join(", ")
            );
        }

        tokio::time::sleep(TERMINATE_POLL_INTERVAL).await;
    }
}

async fn introspect_pg_catalog(client: &Client) -> Result<Vec<(String, String, u64)>> {
    let rows = client
        .query(
            "SELECT n.nspname, c.relname, GREATEST(COALESCE(s.n_live_tup, 0), GREATEST(c.reltuples::bigint, 0))::bigint \
             FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_stat_user_tables s ON s.relid = c.oid \
             WHERE c.relkind IN ('r', 'p') \
               AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
               AND n.nspname !~ '^pg_toast' \
             ORDER BY n.nspname, c.relname",
            &[],
        )
        .await
        .context("failed to introspect PostgreSQL tables")?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let schema: String = row.get(0);
        let table: String = row.get(1);
        let est: i64 = row.get(2);
        out.push((schema, table, u64::try_from(est).unwrap_or(0)));
    }
    Ok(out)
}

async fn introspect_pg_fast(client: &Client) -> Result<BTreeMap<String, u64>> {
    let items = introspect_pg_catalog(client).await?;
    let mut map = BTreeMap::new();
    for (schema, table, est) in items {
        map.insert(format!("{schema}.{table}"), est);
    }
    Ok(map)
}

async fn introspect_pg_diff(client: &Client) -> Result<BTreeMap<String, u64>> {
    let items = introspect_pg_catalog(client).await?;
    let mut map = BTreeMap::new();
    for (schema, table, est) in items {
        let count = if est < EXACT_COUNT_THRESHOLD {
            let sql = format!(
                "SELECT COUNT(*)::bigint FROM {}",
                quote_pg_qualified(&schema, &table)
            );
            let row = client.query_one(&sql, &[]).await.with_context(|| {
                format!("failed to count rows in PostgreSQL table '{schema}.{table}'")
            })?;
            let exact: i64 = row.get(0);
            u64::try_from(exact).unwrap_or(0)
        } else {
            est
        };
        map.insert(format!("{schema}.{table}"), count);
    }
    Ok(map)
}

fn summarize_pg(name: &str, tables: &BTreeMap<String, u64>) -> String {
    let total_rows: u64 = tables.values().sum();
    format!(
        "postgres({name}: {} {}, ~{total_rows} rows)",
        tables.len(),
        if tables.len() == 1 { "table" } else { "tables" }
    )
}

/// Snapshot all configured PostgreSQL databases using `CREATE DATABASE ... WITH TEMPLATE`.
pub fn snap_postgres_dbs(
    canonical_root: &Path,
    snap_id: &str,
    config: &Config,
    skip_missing: bool,
) -> Result<Vec<DatabaseSnapshotMeta>> {
    let pg_configs: Vec<_> = config
        .databases
        .iter()
        .filter_map(|db| match db {
            DatabaseConfig::Postgres {
                name,
                url_envs,
                env_file,
                mode,
                allow_remote,
            } => Some((name, url_envs, env_file.as_deref(), mode, *allow_remote)),
            DatabaseConfig::Sqlite { .. } => None,
        })
        .collect();

    if pg_configs.is_empty() {
        return Ok(Vec::new());
    }

    let mut targets = Vec::with_capacity(pg_configs.len());
    for (name, url_envs, env_file, mode, allow_remote) in pg_configs {
        let target =
            resolve_pg_target(canonical_root, name, url_envs, env_file, mode, allow_remote)?;
        validate_target_db_name(&target.database)?;
        targets.push((name.clone(), target));
    }

    run_async(async move {
        let mut metas = Vec::with_capacity(targets.len());
        let mut created_templates: Vec<(PgTarget, String)> = Vec::new();

        for (name, target) in targets {
            let res: Result<Option<DatabaseSnapshotMeta>> = async {
                let maint_db = maintenance_db_for(&target.database);
                let maint = connect_pg(&target, Some(maint_db)).await?;
                if !db_exists(&maint, &target.database).await? {
                    if skip_missing {
                        return Ok(None);
                    }
                    bail!(
                        "configured PostgreSQL database '{}' ({}) does not exist",
                        name,
                        target.database
                    );
                }

                let version_num = detect_pg_version_num(&maint).await?;
                let tables = {
                    let db_client = connect_pg(&target, None).await?;
                    introspect_pg_fast(&db_client).await?
                };

                let template_db = sanitize_pg_db_name(&format!("unwipe_{snap_id}_{name}"));
                let template_quoted = validate_and_quote_generated_db(&template_db)?;
                let target_quoted = quote_pg_ident(&target.database);

                terminate_and_wait(&maint, &target.database, TERMINATE_TIMEOUT).await?;
                let create_sql =
                    build_create_template_sql(&template_quoted, &target_quoted, version_num);
                maint.execute(&create_sql, &[]).await.with_context(|| {
                    format!("failed to create PostgreSQL snapshot template '{template_db}'")
                })?;

                created_templates.push((target.clone(), template_db.clone()));

                let summary = summarize_pg(&name, &tables);
                Ok(Some(DatabaseSnapshotMeta {
                    name: name.clone(),
                    kind: "postgres".to_string(),
                    summary,
                    artifact: Some(template_db),
                    tables,
                }))
            }
            .await;

            match res {
                Ok(Some(meta)) => metas.push(meta),
                Ok(None) => {}
                Err(err) => {
                    for (t, tmpl) in created_templates.into_iter().rev() {
                        let _ = drop_db_async(&t, &tmpl).await;
                    }
                    return Err(err);
                }
            }
        }

        Ok(metas)
    })
}

/// Verify that all PostgreSQL snapshot templates exist before mutating the workspace on `undo`.
pub fn validate_postgres_templates(
    canonical_root: &Path,
    config: &Config,
    manifest_dbs: &[DatabaseSnapshotMeta],
) -> Result<()> {
    let mut checks = Vec::new();
    for meta in manifest_dbs {
        if meta.kind != "postgres" {
            continue;
        }
        let Some(target) = find_pg_target_in_config(canonical_root, config, &meta.name)? else {
            continue;
        };
        let Some(template_db) = &meta.artifact else {
            bail!(
                "missing template_db name for PostgreSQL database '{}' in manifest",
                meta.name
            );
        };
        validate_and_quote_generated_db(template_db)?;
        checks.push((meta.name.clone(), target, template_db.clone()));
    }

    if checks.is_empty() {
        return Ok(());
    }

    run_async(async move {
        for (name, target, template_db) in checks {
            let maint_db = maintenance_db_for(&target.database);
            let maint = connect_pg(&target, Some(maint_db)).await?;
            if !db_exists(&maint, &template_db).await? {
                bail!("missing PostgreSQL snapshot template '{template_db}' for database '{name}'");
            }
        }
        Ok(())
    })
}

/// Restore all PostgreSQL databases recorded in `manifest_dbs` via `DROP DATABASE` + `CREATE DATABASE ... WITH TEMPLATE`.
pub fn restore_postgres_dbs(
    canonical_root: &Path,
    config: &Config,
    manifest_dbs: &[DatabaseSnapshotMeta],
) -> Result<Vec<String>> {
    let mut tasks = Vec::new();
    for meta in manifest_dbs {
        if meta.kind != "postgres" {
            continue;
        }
        let Some(target) = find_pg_target_in_config(canonical_root, config, &meta.name)? else {
            continue;
        };
        validate_target_db_name(&target.database)?;
        let Some(template_db) = &meta.artifact else {
            bail!(
                "missing template_db name for PostgreSQL database '{}' in manifest",
                meta.name
            );
        };
        validate_and_quote_generated_db(template_db)?;
        tasks.push((target, template_db.clone(), meta.summary.clone()));
    }

    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    run_async(async move {
        let mut summaries = Vec::with_capacity(tasks.len());
        for (target, template_db, summary) in tasks {
            let maint_db = maintenance_db_for(&target.database);
            let maint = connect_pg(&target, Some(maint_db)).await?;
            let version_num = detect_pg_version_num(&maint).await?;

            let target_quoted = quote_pg_ident(&target.database);
            let template_quoted = validate_and_quote_generated_db(&template_db)?;

            terminate_and_wait(&maint, &target.database, TERMINATE_TIMEOUT).await?;
            let drop_sql = format!("DROP DATABASE IF EXISTS {target_quoted}");
            maint.execute(&drop_sql, &[]).await.with_context(|| {
                format!("failed to drop PostgreSQL database '{}'", target.database)
            })?;

            terminate_and_wait(&maint, &template_db, TERMINATE_TIMEOUT).await?;
            let create_sql =
                build_create_template_sql(&target_quoted, &template_quoted, version_num);
            maint.execute(&create_sql, &[]).await.with_context(|| {
                format!(
                    "failed to restore PostgreSQL database '{}' from template '{}'",
                    target.database, template_db
                )
            })?;

            summaries.push(summary);
        }
        Ok(summaries)
    })
}

/// Diff PostgreSQL tables and row counts between snapshot metadata and live database.
pub fn diff_postgres_dbs(
    canonical_root: &Path,
    config: &Config,
    manifest_dbs: &[DatabaseSnapshotMeta],
) -> Result<Vec<PgDiff>> {
    let mut tasks = Vec::new();
    for meta in manifest_dbs {
        if meta.kind != "postgres" {
            continue;
        }
        let Some(target) = find_pg_target_in_config(canonical_root, config, &meta.name)? else {
            continue;
        };
        tasks.push((meta.name.clone(), target, meta.tables.clone()));
    }

    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    run_async(async move {
        let mut diffs = Vec::with_capacity(tasks.len());
        for (name, target, snap_tables) in tasks {
            let maint_db = maintenance_db_for(&target.database);
            let maint = connect_pg(&target, Some(maint_db)).await?;
            let live_tables = if db_exists(&maint, &target.database).await? {
                let db_client = connect_pg(&target, None).await?;
                introspect_pg_diff(&db_client).await?
            } else {
                BTreeMap::new()
            };

            let mut added_tables = Vec::new();
            let mut dropped_tables = Vec::new();
            let mut changed_tables = Vec::new();

            for (table, old_rows) in &snap_tables {
                match live_tables.get(table) {
                    None => dropped_tables.push((table.clone(), *old_rows)),
                    Some(new_rows) if new_rows != old_rows => {
                        changed_tables.push((table.clone(), *old_rows, *new_rows));
                    }
                    Some(_) => {}
                }
            }
            for (table, new_rows) in &live_tables {
                if !snap_tables.contains_key(table) {
                    added_tables.push((table.clone(), *new_rows));
                }
            }

            diffs.push(PgDiff {
                name,
                added_tables,
                dropped_tables,
                changed_tables,
            });
        }
        Ok(diffs)
    })
}

/// Clone `target.database` into a new worktree database `branch_db_name` via `WITH TEMPLATE`.
pub fn branch_postgres_db(target: &PgTarget, branch_db_name: &str) -> Result<()> {
    validate_target_db_name(&target.database)?;
    let branch_quoted = validate_and_quote_generated_db(branch_db_name)?;
    let target_quoted = quote_pg_ident(&target.database);
    let target = target.clone();

    run_async(async move {
        let maint_db = maintenance_db_for(&target.database);
        let maint = connect_pg(&target, Some(maint_db)).await?;
        let version_num = detect_pg_version_num(&maint).await?;
        terminate_and_wait(&maint, &target.database, TERMINATE_TIMEOUT).await?;
        let sql = build_create_template_sql(&branch_quoted, &target_quoted, version_num);
        maint
            .execute(&sql, &[])
            .await
            .with_context(|| format!("failed to branch PostgreSQL database '{branch_quoted}'"))?;
        Ok(())
    })
}

async fn drop_db_async(target: &PgTarget, db_name: &str) -> Result<()> {
    let db_quoted = validate_and_quote_generated_db(db_name)?;
    let maint_db = maintenance_db_for(&target.database);
    let maint = connect_pg(target, Some(maint_db)).await?;
    terminate_and_wait(&maint, db_name, TERMINATE_TIMEOUT).await?;
    let sql = format!("DROP DATABASE IF EXISTS {db_quoted}");
    maint
        .execute(&sql, &[])
        .await
        .with_context(|| format!("failed to drop PostgreSQL database '{db_name}'"))?;
    Ok(())
}

/// Terminate active sessions and drop a generated PostgreSQL database (template or worktree branch).
pub fn drop_postgres_db(target: &PgTarget, db_name: &str) -> Result<()> {
    let target = target.clone();
    let db_name = db_name.to_string();
    run_async(async move { drop_db_async(&target, &db_name).await })
}

/// Drop PostgreSQL template databases referenced by pruned manifests (unless still referenced by a kept manifest).
pub fn prune_postgres_templates(
    canonical_root: &Path,
    config: &Config,
    pruned_manifests: &[Manifest],
    kept_templates: &HashSet<String>,
) -> Result<usize> {
    let mut to_drop: Vec<(PgTarget, String)> = Vec::new();
    let mut seen = HashSet::new();

    for manifest in pruned_manifests {
        for meta in &manifest.databases {
            if meta.kind != "postgres" {
                continue;
            }
            let Some(tmpl) = &meta.artifact else {
                continue;
            };
            if kept_templates.contains(tmpl) || !seen.insert(tmpl.clone()) {
                continue;
            }
            if let Some(target) = find_pg_target_in_config(canonical_root, config, &meta.name)? {
                to_drop.push((target, tmpl.clone()));
            }
        }
    }

    if to_drop.is_empty() {
        return Ok(0);
    }

    run_async(async move {
        let mut dropped = 0usize;
        for (target, tmpl) in to_drop {
            drop_db_async(&target, &tmpl).await?;
            dropped += 1;
        }
        Ok(dropped)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::UnwipeError;
    use tempfile::TempDir;

    #[test]
    fn builds_strategy_file_copy_only_on_pg15_plus() {
        assert_eq!(
            build_create_template_sql("\"unwipe_1\"", "\"app\"", 150_000),
            "CREATE DATABASE \"unwipe_1\" WITH TEMPLATE \"app\" STRATEGY FILE_COPY"
        );
        assert_eq!(
            build_create_template_sql("\"unwipe_1\"", "\"app\"", 160_004),
            "CREATE DATABASE \"unwipe_1\" WITH TEMPLATE \"app\" STRATEGY FILE_COPY"
        );
        assert_eq!(
            build_create_template_sql("\"unwipe_1\"", "\"app\"", 140_011),
            "CREATE DATABASE \"unwipe_1\" WITH TEMPLATE \"app\""
        );
    }

    #[test]
    fn resolve_pg_target_reads_env_and_enforces_security_boundaries() {
        let dir = TempDir::new().unwrap();
        let canon = fs::canonicalize(dir.path()).unwrap();
        fs::write(
            canon.join(".env"),
            "DATABASE_URL=\"postgres://postgres:pw@localhost:5432/local_db?schema=public\" # dev\n",
        )
        .unwrap();
        fs::write(
            canon.join(".env.remote"),
            "DATABASE_URL=\"postgres://postgres:pw@db.xyz.supabase.co:5432/postgres\"\n",
        )
        .unwrap();

        let envs = vec!["DATABASE_URL".to_string()];

        // Valid .env lookup
        let ok = resolve_pg_target(&canon, "main_pg", &envs, Some(".env"), "template_db", false)
            .unwrap();
        assert_eq!(ok.database, "local_db");

        // Path-traversal env_file rejection
        let trav = resolve_pg_target(
            &canon,
            "main_pg",
            &envs,
            Some("../../etc/passwd"),
            "template_db",
            false,
        )
        .unwrap_err();
        assert!(matches!(
            trav.downcast_ref::<UnwipeError>(),
            Some(UnwipeError::PathTraversal { .. })
        ));

        // Unsupported mode rejection
        let mode_err =
            resolve_pg_target(&canon, "main_pg", &envs, Some(".env"), "docker_cow", false)
                .unwrap_err();
        assert!(mode_err.to_string().contains("template_db"));

        // Remote URL blocked when allow_remote = false
        let remote_err = resolve_pg_target(
            &canon,
            "main_pg",
            &envs,
            Some(".env.remote"),
            "template_db",
            false,
        )
        .unwrap_err();
        assert!(matches!(
            remote_err.downcast_ref::<UnwipeError>(),
            Some(UnwipeError::RemoteDatabaseBlocked { .. })
        ));
    }
}

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;

use crate::config::{Config, DatabaseConfig, is_env_filename, is_excluded_rel};
use crate::drivers::files::{normalize_rel_path, validate_safe_rel_path};
use crate::drivers::pg_url::{PgTarget, rewrite_url_database, sanitize_pg_db_name};
use crate::drivers::postgres::{branch_postgres_db, drop_postgres_db, resolve_pg_target};
use crate::drivers::sqlite::{clone_sqlite_db, normalize_config_sqlite_rel};
use crate::git::{
    git_branch_delete_force, git_branch_delete_safe, git_worktree_add, git_worktree_remove,
    head_info,
};
use crate::manifest::{Index, PgBranchClone, WorktreeRecord};
use crate::storage::cow::atomic_write_bytes;
use crate::storage::lock::UnwipeLock;
use crate::storage::{
    WORKTREES_DIR_NAME, ensure_private_dir, require_initialized_unwipe, unwipe_dir,
};

/// Validate `<NAME>` against argument-injection / path-traversal patterns and normalize
/// into a safe lowercase slug matching `^[a-z0-9_]+$`.
pub fn sanitize_worktree_slug(raw: &str) -> Result<String> {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw.contains("..")
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains('\0')
    {
        bail!(
            "unsafe worktree name '{raw}': must not start with '-' or contain '..', path separators, or null bytes"
        );
    }

    if !raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid worktree name '{raw}': only ASCII letters, digits, '-' and '_' are allowed");
    }

    let slug: String = raw
        .chars()
        .map(|c| {
            if c == '-' {
                '_'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    let trimmed = slug.trim_matches('_').to_string();
    if trimmed.is_empty() || !trimmed.chars().any(|c| c.is_ascii_alphanumeric()) {
        bail!("worktree name '{raw}' produced an empty slug");
    }
    Ok(trimmed)
}

fn resolve_worktree_target_dir(
    canonical_root: &Path,
    unwipe: &Path,
    slug: &str,
    explicit_path: Option<&Path>,
) -> Result<PathBuf> {
    let target = match explicit_path {
        None => {
            let root = unwipe.join(WORKTREES_DIR_NAME);
            ensure_private_dir(&root)?;
            root.join(slug)
        }
        Some(p) => {
            let raw_str = p.to_string_lossy();
            if p.as_os_str().is_empty() || raw_str.starts_with('-') || raw_str.contains('\0') {
                bail!("invalid worktree target path '{}'", p.display());
            }
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                canonical_root.join(p)
            };
            let parent = abs
                .parent()
                .with_context(|| format!("worktree path has no parent: {}", abs.display()))?;
            let leaf = abs
                .file_name()
                .with_context(|| format!("worktree path has no file name: {}", abs.display()))?;
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create parent directory for worktree {}",
                    parent.display()
                )
            })?;
            let canon_parent = fs::canonicalize(parent).with_context(|| {
                format!(
                    "failed to canonicalize worktree parent {}",
                    parent.display()
                )
            })?;
            canon_parent.join(leaf)
        }
    };

    if target.exists() {
        bail!(
            "worktree target directory already exists: {}",
            target.display()
        );
    }
    Ok(target)
}

fn discover_env_files(canonical_root: &Path, config: &Config) -> Result<Vec<String>> {
    let mut env_files = Vec::new();
    let exclude = config.files.exclude.clone();
    let root_buf = canonical_root.to_path_buf();

    let walker = WalkBuilder::new(canonical_root)
        .hidden(false)
        .git_ignore(false)
        .git_global(false)
        .git_exclude(false)
        .ignore(false)
        .parents(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            let Ok(rel) = entry.path().strip_prefix(&root_buf) else {
                return true;
            };
            if rel.as_os_str().is_empty() {
                return true;
            }
            !is_excluded_rel(rel, &exclude)
        })
        .build();

    for entry in walker.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_env_filename(name) {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(canonical_root) {
            env_files.push(normalize_rel_path(rel)?);
        }
    }

    env_files.sort();
    Ok(env_files)
}

/// Rewrite database URLs for matching env variable keys inside a `.env*` file while
/// preserving comments, blank lines, quotes (`"` / `'`), `export ` prefixes, and inline comments.
pub fn rewrite_env_content(
    content: &str,
    replacements: &BTreeMap<String, String>,
) -> Result<String> {
    if replacements.is_empty() {
        return Ok(content.to_string());
    }

    let mut out = String::with_capacity(content.len() + 64);

    for chunk in content.split_inclusive('\n') {
        let (line, eol) = if let Some(s) = chunk.strip_suffix("\r\n") {
            (s, "\r\n")
        } else if let Some(s) = chunk.strip_suffix('\n') {
            (s, "\n")
        } else {
            (chunk, "")
        };

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push_str(line);
            out.push_str(eol);
            continue;
        }

        let leading_ws_len = line.len() - line.trim_start().len();
        let leading_ws = line.get(..leading_ws_len).unwrap_or("");
        let after_leading = line.get(leading_ws_len..).unwrap_or("");

        let (export_prefix, body) = match after_leading.strip_prefix("export") {
            Some(rest) if rest.starts_with(char::is_whitespace) => {
                let ws_after_export = rest.len() - rest.trim_start().len();
                let exp_len = "export".len() + ws_after_export;
                (
                    after_leading.get(..exp_len).unwrap_or("export "),
                    after_leading.get(exp_len..).unwrap_or(""),
                )
            }
            _ => ("", after_leading),
        };

        let Some((lhs, rhs)) = body.split_once('=') else {
            out.push_str(line);
            out.push_str(eol);
            continue;
        };

        let key = lhs.trim();
        let Some(new_db) = replacements.get(key) else {
            out.push_str(line);
            out.push_str(eol);
            continue;
        };

        let rhs_ws_len = rhs.len() - rhs.trim_start().len();
        let rhs_ws = rhs.get(..rhs_ws_len).unwrap_or("");
        let val_part = rhs.get(rhs_ws_len..).unwrap_or("");

        let rewritten_rhs = if let Some(quote) =
            val_part.chars().next().filter(|c| *c == '"' || *c == '\'')
            && let Some(after_quote) = val_part.strip_prefix(quote)
        {
            if let Some(end_q) = after_quote.find(quote) {
                let raw_url = after_quote.get(..end_q).unwrap_or("");
                if raw_url.is_empty() {
                    rhs.to_string()
                } else {
                    let trailing = after_quote.get(end_q + 1..).unwrap_or("");
                    let new_url = rewrite_url_database(raw_url, new_db)?;
                    format!("{rhs_ws}{quote}{new_url}{quote}{trailing}")
                }
            } else {
                rhs.to_string()
            }
        } else {
            let url_end = val_part.find(char::is_whitespace).unwrap_or(val_part.len());
            let raw_url = val_part.get(..url_end).unwrap_or("");
            if raw_url.is_empty() {
                rhs.to_string()
            } else {
                let trailing = val_part.get(url_end..).unwrap_or("");
                let new_url = rewrite_url_database(raw_url, new_db)?;
                format!("{rhs_ws}{new_url}{trailing}")
            }
        };

        out.push_str(leading_ws);
        out.push_str(export_prefix);
        out.push_str(lhs);
        out.push('=');
        out.push_str(&rewritten_rhs);
        out.push_str(eol);
    }

    Ok(out)
}

struct PreparedPgBranch {
    config_name: String,
    target: PgTarget,
    cloned_db: String,
    url_envs: Vec<String>,
    env_file: Option<String>,
}

/// Create an isolated git worktree, copy `.env*` files, clone SQLite/PostgreSQL databases,
/// rewrite `.env*` connection URLs, and record the worktree in `.unwipe/index.json`.
pub fn create_worktree(
    root: &Path,
    name: &str,
    explicit_path: Option<&Path>,
) -> Result<WorktreeRecord> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let unwipe = require_initialized_unwipe(&canonical_root)?;
    let _lock = UnwipeLock::acquire(&unwipe)?;

    let config = Config::load(&unwipe)?;
    let mut index = Index::load(&unwipe)?;

    let git = head_info(&canonical_root);
    if !git.is_repo {
        bail!(
            "{} is not inside a git repository; `unwipe branch` requires git",
            canonical_root.display()
        );
    }

    let slug = sanitize_worktree_slug(name)?;
    if index.worktrees.contains_key(&slug)
        || index
            .worktrees
            .values()
            .any(|w| w.name == name || w.slug == slug)
    {
        bail!("worktree '{name}' (slug '{slug}') already exists in .unwipe/index.json");
    }

    let target_dir = resolve_worktree_target_dir(&canonical_root, &unwipe, &slug, explicit_path)?;
    let branch = format!("worktree/{slug}");

    // Validate all Postgres targets BEFORE calling `git worktree add`.
    let mut pg_plans = Vec::new();
    let mut sqlite_plans = Vec::new();
    for db in &config.databases {
        match db {
            DatabaseConfig::Sqlite {
                name: db_name,
                path,
            } => {
                let rel = normalize_config_sqlite_rel(path);
                let src_path = validate_safe_rel_path(&canonical_root, &rel)?;
                if !src_path.is_file() {
                    bail!(
                        "configured SQLite database '{}' does not exist at {}",
                        db_name,
                        src_path.display()
                    );
                }
                sqlite_plans.push((db_name.clone(), rel, src_path));
            }
            DatabaseConfig::Postgres {
                name: db_name,
                url_envs,
                env_file,
                mode,
                allow_remote,
            } => {
                let target = resolve_pg_target(
                    &canonical_root,
                    db_name,
                    url_envs,
                    env_file.as_deref(),
                    mode,
                    *allow_remote,
                )?;
                let cloned_db = sanitize_pg_db_name(&format!("{}_wt_{}", target.database, slug));
                let norm_env = env_file.as_deref().map(normalize_config_sqlite_rel);
                pg_plans.push(PreparedPgBranch {
                    config_name: db_name.clone(),
                    target,
                    cloned_db,
                    url_envs: url_envs.clone(),
                    env_file: norm_env,
                });
            }
        }
    }

    let env_files = discover_env_files(&canonical_root, &config)?;

    git_worktree_add(&canonical_root, &branch, &target_dir)?;

    let mut created_pg: Vec<(PgTarget, String)> = Vec::new();
    let setup_res: Result<(Vec<String>, Vec<PgBranchClone>)> = (|| {
        let wt_canonical = fs::canonicalize(&target_dir)
            .with_context(|| format!("failed to canonicalize worktree {}", target_dir.display()))?;

        // 1. Copy discovered .env* files from main repo into matching relative paths in worktree.
        let mut copied_envs: Vec<(String, PathBuf, u32)> = Vec::with_capacity(env_files.len());
        for rel_env in &env_files {
            let src_env = validate_safe_rel_path(&canonical_root, rel_env)?;
            let dst_env = validate_safe_rel_path(&wt_canonical, rel_env)?;
            let bytes = fs::read(&src_env)
                .with_context(|| format!("failed to read {}", src_env.display()))?;
            let mode = file_mode(&src_env);
            atomic_write_bytes(&dst_env, &bytes, false, Some(mode))?;
            copied_envs.push((rel_env.clone(), dst_env, mode));
        }

        // 2. Clone configured SQLite DBs via WAL-safe Backup.
        let mut db_labels = Vec::new();
        for (db_name, rel, src_path) in &sqlite_plans {
            let dst_db = validate_safe_rel_path(&wt_canonical, rel)?;
            clone_sqlite_db(src_path, &dst_db)?;
            db_labels.push(format!("sqlite:{db_name} ({rel})"));
        }

        // 3. Branch unique configured PostgreSQL DBs and collect per-env-file URL rewrites.
        let mut pg_clones = Vec::new();
        let mut branched_targets = HashSet::new();
        for plan in &pg_plans {
            if !branched_targets.insert(plan.target.dedup_key()) {
                continue;
            }
            branch_postgres_db(&plan.target, &plan.cloned_db)?;
            created_pg.push((plan.target.clone(), plan.cloned_db.clone()));
            db_labels.push(format!(
                "postgres:{} ({})",
                plan.config_name, plan.cloned_db
            ));
            pg_clones.push(PgBranchClone {
                config_name: plan.config_name.clone(),
                db_name: plan.cloned_db.clone(),
            });
        }

        // 4. Rewrite DATABASE_URL / DIRECT_URL in worktree .env* files while preserving formatting.
        for (rel_env, dst_env, mode) in &copied_envs {
            let mut replacements = BTreeMap::new();
            for plan in &pg_plans {
                let applies = match &plan.env_file {
                    Some(ef) => ef == rel_env,
                    None => true,
                };
                if applies {
                    for key in &plan.url_envs {
                        replacements.insert(key.clone(), plan.cloned_db.clone());
                    }
                }
            }
            if replacements.is_empty() {
                continue;
            }
            let raw = fs::read_to_string(dst_env)
                .with_context(|| format!("failed to read {}", dst_env.display()))?;
            let patched = rewrite_env_content(&raw, &replacements)?;
            atomic_write_bytes(dst_env, patched.as_bytes(), false, Some(*mode))?;
        }

        Ok((db_labels, pg_clones))
    })();

    let (databases, pg_clones) = match setup_res {
        Ok(res) => res,
        Err(err) => {
            for (t, cloned_db) in created_pg.into_iter().rev() {
                let _ = drop_postgres_db(&t, &cloned_db);
            }
            let _ = git_worktree_remove(&canonical_root, &target_dir);
            git_branch_delete_force(&canonical_root, &branch);
            if target_dir.exists() {
                let _ = fs::remove_dir_all(&target_dir);
            }
            return Err(err);
        }
    };

    let final_path = fs::canonicalize(&target_dir).unwrap_or(target_dir);
    let record = WorktreeRecord {
        name: name.to_string(),
        slug: slug.clone(),
        path: final_path.to_string_lossy().into_owned(),
        branch,
        databases,
        pg_clones,
    };

    index.worktrees.insert(slug, record.clone());
    index.save(&unwipe)?;

    Ok(record)
}

fn file_mode(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(path)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0o600)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0o644
    }
}

fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = fs::canonicalize(path) {
        return Some(canon);
    }
    let mut suffix = Vec::new();
    let mut cur = Some(path);
    while let Some(p) = cur {
        if let Ok(canon) = fs::canonicalize(p) {
            let mut out = canon;
            for seg in suffix.into_iter().rev() {
                out.push(seg);
            }
            return Some(out);
        }
        suffix.push(p.file_name()?.to_os_string());
        cur = p.parent();
    }
    None
}

fn find_worktree_key(
    worktrees: &BTreeMap<String, WorktreeRecord>,
    canonical_root: &Path,
    query: &str,
) -> Option<String> {
    if worktrees.contains_key(query) {
        return Some(query.to_string());
    }
    for (k, rec) in worktrees {
        if rec.name == query || rec.slug == query || rec.branch == query {
            return Some(k.clone());
        }
    }

    let q_path = Path::new(query);
    let abs_q = if q_path.is_absolute() {
        q_path.to_path_buf()
    } else {
        canonical_root.join(q_path)
    };
    let canon_q = canonicalize_best_effort(&abs_q);

    for (k, rec) in worktrees {
        let rec_path = Path::new(&rec.path);
        if rec_path == abs_q || rec.path == query {
            return Some(k.clone());
        }
        if let Some(cq) = &canon_q
            && let Some(crec) = canonicalize_best_effort(rec_path)
            && &crec == cq
        {
            return Some(k.clone());
        }
    }

    None
}

/// Drop cloned Postgres DBs, remove git worktree, safely delete branch if merged, and update `index.json`.
pub fn remove_worktree(root: &Path, name_or_path: &str) -> Result<WorktreeRecord> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let unwipe = require_initialized_unwipe(&canonical_root)?;
    let _lock = UnwipeLock::acquire(&unwipe)?;

    let config = Config::load(&unwipe)?;
    let mut index = Index::load(&unwipe)?;

    let key = find_worktree_key(&index.worktrees, &canonical_root, name_or_path)
        .with_context(|| format!("worktree '{name_or_path}' not found"))?;
    let record = index
        .worktrees
        .get(&key)
        .cloned()
        .with_context(|| format!("worktree '{name_or_path}' not found"))?;

    if !record.pg_clones.is_empty() {
        let mut pg_targets: HashMap<&str, PgTarget> = HashMap::new();
        for db in &config.databases {
            if let DatabaseConfig::Postgres {
                name,
                url_envs,
                env_file,
                mode,
                allow_remote,
            } = db
            {
                let target = resolve_pg_target(
                    &canonical_root,
                    name,
                    url_envs,
                    env_file.as_deref(),
                    mode,
                    *allow_remote,
                )?;
                pg_targets.insert(name.as_str(), target);
            }
        }

        for clone in &record.pg_clones {
            if let Some(target) = pg_targets.get(clone.config_name.as_str()) {
                drop_postgres_db(target, &clone.db_name)?;
            }
        }
    }

    git_worktree_remove(&canonical_root, Path::new(&record.path))?;
    let _ = git_branch_delete_safe(&canonical_root, &record.branch)?;

    index.worktrees.remove(&key);
    index.save(&unwipe)?;

    Ok(record)
}

pub fn list_worktrees(root: &Path) -> Result<Vec<WorktreeRecord>> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let unwipe = unwipe_dir(&canonical_root);
    let _cfg = Config::load(&unwipe)?;
    let index = Index::load(&unwipe)?;
    Ok(index.worktrees.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_normalizes_worktree_slugs() {
        assert_eq!(sanitize_worktree_slug("agent-1").unwrap(), "agent_1");
        assert_eq!(sanitize_worktree_slug("Fix_Auth").unwrap(), "fix_auth");

        for bad in [
            "",
            "-flag",
            "--orphan",
            "../escape",
            "a/b",
            "a\\b",
            "bad name",
            "bad;rm",
            "___",
        ] {
            assert!(
                sanitize_worktree_slug(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn rewrites_env_content_preserving_comments_quotes_exports_and_query_params() {
        let input = "\
# Primary database config\n\
\n\
export DATABASE_URL=\"postgres://postgres:pw@localhost:5432/app_dev?schema=public&pgbouncer=true\" # prisma\n\
DIRECT_URL='postgresql://postgres:pw@127.0.0.1:5432/app_dev?sslmode=disable'\n\
UNRELATED_URL=postgres://localhost:5432/other_db\n\
PLAIN_DATABASE_URL=postgres://localhost:5432/app_dev # inline\n\
STRIPE_KEY=\"sk_test_123\"\n";

        let mut repl = BTreeMap::new();
        repl.insert("DATABASE_URL".to_string(), "app_dev_wt_agent_1".to_string());
        repl.insert("DIRECT_URL".to_string(), "app_dev_wt_agent_1".to_string());
        repl.insert(
            "PLAIN_DATABASE_URL".to_string(),
            "app_dev_wt_agent_1".to_string(),
        );

        let expected = "\
# Primary database config\n\
\n\
export DATABASE_URL=\"postgres://postgres:pw@localhost:5432/app_dev_wt_agent_1?schema=public&pgbouncer=true\" # prisma\n\
DIRECT_URL='postgresql://postgres:pw@127.0.0.1:5432/app_dev_wt_agent_1?sslmode=disable'\n\
UNRELATED_URL=postgres://localhost:5432/other_db\n\
PLAIN_DATABASE_URL=postgres://localhost:5432/app_dev_wt_agent_1 # inline\n\
STRIPE_KEY=\"sk_test_123\"\n";

        let actual = rewrite_env_content(input, &repl).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn rewrites_env_content_keeps_empty_quoted_values_unchanged() {
        let input = "DATABASE_URL=\"postgres://postgres:pw@localhost:5432/app\"\nDIRECT_URL=\"\"\nALT_URL=''\n";
        let mut repl = BTreeMap::new();
        repl.insert("DATABASE_URL".to_string(), "app_wt_1".to_string());
        repl.insert("DIRECT_URL".to_string(), "app_wt_1".to_string());
        repl.insert("ALT_URL".to_string(), "app_wt_1".to_string());

        let expected = "DATABASE_URL=\"postgres://postgres:pw@localhost:5432/app_wt_1\"\nDIRECT_URL=\"\"\nALT_URL=''\n";
        assert_eq!(rewrite_env_content(input, &repl).unwrap(), expected);
    }
}

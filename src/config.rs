use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use crate::error::UnwipeError;
use crate::git::{ensure_git_exclude, head_info};
use crate::manifest::Index;
use crate::storage::cow::atomic_write_bytes;
use crate::storage::lock::UnwipeLock;
use crate::storage::{
    blobs_dir, config_path, ensure_private_dir, index_path, snapshots_dir, unwipe_dir,
};

pub const DEFAULT_INCLUDE_IGNORED: &[&str] =
    &[".env", ".env.local", ".env.development", ".env.test"];

pub const DEFAULT_EXCLUDE: &[&str] = &[
    ".git",
    ".unwipe",
    "node_modules",
    "target",
    ".next",
    "dist",
    "build",
    "venv",
    ".venv",
    "__pycache__",
];

pub const DEFAULT_MAX_FILE_SIZE_MB: u64 = 50;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub version: u32,
    pub files: FilesConfig,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<DatabaseConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilesConfig {
    pub include_ignored: Vec<String>,
    pub exclude: Vec<String>,
    pub max_file_size_mb: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DatabaseConfig {
    Sqlite {
        name: String,
        path: String,
    },
    Postgres {
        name: String,
        url_envs: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env_file: Option<String>,
        #[serde(default = "default_pg_mode")]
        mode: String,
        #[serde(default)]
        allow_remote: bool,
    },
}

fn default_pg_mode() -> String {
    "template_db".to_string()
}

impl Default for FilesConfig {
    fn default() -> Self {
        Self {
            include_ignored: DEFAULT_INCLUDE_IGNORED
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            exclude: DEFAULT_EXCLUDE.iter().map(|s| (*s).to_string()).collect(),
            max_file_size_mb: DEFAULT_MAX_FILE_SIZE_MB,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            files: FilesConfig::default(),
            databases: Vec::new(),
        }
    }
}

impl Config {
    pub fn load(unwipe: &Path) -> Result<Self> {
        let path = config_path(unwipe);
        if !path.exists() {
            let root = unwipe.parent().unwrap_or(unwipe).to_path_buf();
            return Err(UnwipeError::NotInitialized { root }.into());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let cfg: Config =
            toml::from_str(&raw).with_context(|| format!("failed to parse {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, unwipe: &Path) -> Result<()> {
        let path = config_path(unwipe);
        let toml_str = toml::to_string_pretty(self).context("failed to serialize config.toml")?;
        atomic_write_bytes(&path, toml_str.as_bytes(), true, Some(0o600))
    }
}

#[derive(Debug, Clone)]
pub struct InitSummary {
    pub root: PathBuf,
    pub already_initialized: bool,
    pub git_detected: bool,
    pub git_exclude_updated: bool,
    pub env_files_detected: Vec<String>,
    pub databases_detected: usize,
}

/// Initialize `.unwipe/` in `root` idempotently, auto-detecting `.git`, `.env*`, SQLite, and Postgres env vars.
pub fn init_project(root: &Path) -> Result<InitSummary> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize project root {}", root.display()))?;
    let unwipe = unwipe_dir(&canonical_root);
    ensure_private_dir(&unwipe)?;

    let _lock = UnwipeLock::acquire(&unwipe)?;
    ensure_private_dir(&blobs_dir(&unwipe))?;
    ensure_private_dir(&snapshots_dir(&unwipe))?;

    let git = head_info(&canonical_root);
    let git_exclude_updated = if git.is_repo {
        ensure_git_exclude(&canonical_root)?
    } else {
        false
    };

    if !index_path(&unwipe).exists() {
        Index::default().save(&unwipe)?;
    }

    let cfg_path = config_path(&unwipe);
    if cfg_path.exists() {
        let existing = Config::load(&unwipe)?;
        return Ok(InitSummary {
            root: canonical_root,
            already_initialized: true,
            git_detected: git.is_repo,
            git_exclude_updated,
            env_files_detected: Vec::new(),
            databases_detected: existing.databases.len(),
        });
    }

    let detected = scan_project(&canonical_root);

    let mut include_ignored: Vec<String> = DEFAULT_INCLUDE_IGNORED
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    for env_name in &detected.extra_env_basenames {
        if !include_ignored.iter().any(|x| x == env_name) {
            include_ignored.push(env_name.clone());
        }
    }

    let config = Config {
        version: 1,
        files: FilesConfig {
            include_ignored,
            exclude: DEFAULT_EXCLUDE.iter().map(|s| (*s).to_string()).collect(),
            max_file_size_mb: DEFAULT_MAX_FILE_SIZE_MB,
        },
        databases: detected.databases,
    };
    config.save(&unwipe)?;

    Ok(InitSummary {
        root: canonical_root,
        already_initialized: false,
        git_detected: git.is_repo,
        git_exclude_updated,
        env_files_detected: detected.env_files,
        databases_detected: config.databases.len(),
    })
}

struct DetectedResources {
    env_files: Vec<String>,
    extra_env_basenames: BTreeSet<String>,
    databases: Vec<DatabaseConfig>,
}

pub(crate) fn is_excluded_rel<S: AsRef<str>>(rel: &Path, exclude: &[S]) -> bool {
    rel.components().any(|c| {
        let s = c.as_os_str().to_string_lossy();
        s == ".unwipe" || s == ".git" || exclude.iter().any(|ex| ex.as_ref() == s.as_ref())
    })
}

pub(crate) fn is_env_filename(name: &str) -> bool {
    name == ".env" || (name.starts_with(".env.") && !name.ends_with(".example"))
}

fn is_sqlite_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".db") || lower.ends_with(".sqlite") || lower.ends_with(".sqlite3")
}

fn sanitize_db_label(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "db".to_string()
    } else {
        trimmed
    }
}

pub(crate) fn extract_env_value(raw: &str) -> &str {
    let s = raw.trim_start();
    if let Some(rest) = s.strip_prefix('"') {
        return rest.split('"').next().unwrap_or(rest);
    }
    if let Some(rest) = s.strip_prefix('\'') {
        return rest.split('\'').next().unwrap_or(rest);
    }
    s.split_whitespace().next().unwrap_or("")
}

pub(crate) fn find_env_var_in_content(content: &str, target_key: &str) -> Option<String> {
    let mut found = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let without_export = trimmed
            .strip_prefix("export")
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((key, val)) = without_export.split_once('=') else {
            continue;
        };
        if key.trim() == target_key {
            let v = extract_env_value(val);
            if !v.is_empty() {
                found = Some(v.to_string());
            }
        }
    }
    found
}

fn parse_pg_env_keys(content: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for key in ["DATABASE_URL", "DIRECT_URL"] {
        if let Some(val) = find_env_var_in_content(content, key)
            && (val.starts_with("postgres://") || val.starts_with("postgresql://"))
        {
            keys.push(key.to_string());
        }
    }
    keys
}

fn scan_project(root: &Path) -> DetectedResources {
    let mut env_files = Vec::new();
    let mut extra_env_basenames = BTreeSet::new();
    let mut sqlite_paths = Vec::new();
    let mut pg_by_env: BTreeMap<String, Vec<String>> = BTreeMap::new();

    let root_buf = root.to_path_buf();
    let walker = WalkBuilder::new(root)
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
            !is_excluded_rel(rel, DEFAULT_EXCLUDE)
        })
        .build();

    for entry in walker.flatten() {
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if is_env_filename(name) {
            env_files.push(rel_str.clone());
            if !DEFAULT_INCLUDE_IGNORED.contains(&name) {
                extra_env_basenames.insert(name.to_string());
            }
            if let Ok(content) = fs::read_to_string(path) {
                let keys = parse_pg_env_keys(&content);
                if !keys.is_empty() {
                    pg_by_env.insert(rel_str.clone(), keys);
                }
            }
        } else if is_sqlite_filename(name) {
            sqlite_paths.push(format!("./{rel_str}"));
        }
    }

    env_files.sort();
    sqlite_paths.sort();

    let mut databases = Vec::new();
    let mut used_names = BTreeSet::new();

    for (idx, sqlite_rel) in sqlite_paths.iter().enumerate() {
        let base = if sqlite_paths.len() == 1 {
            "main_sqlite".to_string()
        } else {
            let stem = Path::new(sqlite_rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("sqlite");
            format!("{}_{}", sanitize_db_label(stem), idx + 1)
        };
        used_names.insert(base.clone());
        databases.push(DatabaseConfig::Sqlite {
            name: base,
            path: sqlite_rel.clone(),
        });
    }

    if pg_by_env.is_empty() {
        let proc_keys: Vec<String> = ["DATABASE_URL", "DIRECT_URL"]
            .into_iter()
            .filter(|k| {
                std::env::var(k)
                    .map(|v| v.starts_with("postgres://") || v.starts_with("postgresql://"))
                    .unwrap_or(false)
            })
            .map(str::to_string)
            .collect();
        if !proc_keys.is_empty() {
            databases.push(DatabaseConfig::Postgres {
                name: "main_pg".to_string(),
                url_envs: proc_keys,
                env_file: None,
                mode: default_pg_mode(),
                allow_remote: false,
            });
        }
    } else {
        for (idx, (env_rel, keys)) in pg_by_env.into_iter().enumerate() {
            let mut name = if idx == 0 {
                "main_pg".to_string()
            } else {
                let parent = Path::new(&env_rel)
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("pg");
                format!("{}_pg", sanitize_db_label(parent))
            };
            while used_names.contains(&name) {
                name = format!("{name}_{}", idx + 1);
            }
            used_names.insert(name.clone());
            databases.push(DatabaseConfig::Postgres {
                name,
                url_envs: keys,
                env_file: Some(env_rel),
                mode: default_pg_mode(),
                allow_remote: false,
            });
        }
    }

    DetectedResources {
        env_files,
        extra_env_basenames,
        databases,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_pg_env_keys_with_export_quotes_and_inline_comments() {
        let content = r#"
# DATABASE_URL=postgres://ignored/comment
export DATABASE_URL="postgres://postgres:pw@localhost:5432/app?schema=public" # local
DIRECT_URL='postgresql://postgres:pw@127.0.0.1:5432/app' # direct
OTHER_URL=postgres://localhost:5432/ignored
"#;
        assert_eq!(
            parse_pg_env_keys(content),
            vec!["DATABASE_URL".to_string(), "DIRECT_URL".to_string()]
        );

        let unquoted_comment = "DATABASE_URL=postgres://localhost:5432/app # unquoted comment\n";
        assert_eq!(
            parse_pg_env_keys(unquoted_comment),
            vec!["DATABASE_URL".to_string()]
        );
    }

    #[test]
    fn init_detects_sqlite_and_is_idempotent() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("prisma")).unwrap();
        fs::write(root.join("prisma/dev.db"), b"SQLite format 3\0").unwrap();
        fs::write(
            root.join(".env"),
            "export DATABASE_URL=\"postgres://localhost:5432/app\" # dev\n",
        )
        .unwrap();

        let s1 = init_project(root).unwrap();
        assert!(!s1.already_initialized);
        assert_eq!(s1.databases_detected, 2);

        let uw = unwipe_dir(root);
        let mut cfg = Config::load(&uw).unwrap();
        assert!(cfg.databases.iter().any(|d| matches!(
            d,
            DatabaseConfig::Sqlite { path, .. } if path == "./prisma/dev.db"
        )));
        assert!(cfg.databases.iter().any(|d| matches!(
            d,
            DatabaseConfig::Postgres { url_envs, .. } if url_envs == &vec!["DATABASE_URL".to_string()]
        )));

        // Customize config and add another db file; repeat init must preserve existing config without rescanning.
        cfg.files.max_file_size_mb = 123;
        cfg.save(&uw).unwrap();
        fs::write(root.join("extra.sqlite3"), b"SQLite format 3\0").unwrap();

        let s2 = init_project(root).unwrap();
        assert!(s2.already_initialized);
        assert!(s2.env_files_detected.is_empty());
        assert_eq!(s2.databases_detected, 2);
        let reloaded = Config::load(&uw).unwrap();
        assert_eq!(reloaded.files.max_file_size_mb, 123);
    }
}

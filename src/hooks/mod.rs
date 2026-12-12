pub mod claude;
pub mod codex;
pub mod gemini;

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::RegexSet;
use serde_json::{Map, Value, json};

use crate::cli::{Harness, InstallTarget};
use crate::drivers::files::snap_workspace;
use crate::error::UnwipeError;
use crate::storage::cow::atomic_write_bytes;
use crate::storage::find_initialized_root;

pub const MAX_HOOK_STDIN_BYTES: usize = 1_048_576;

static RISKY_COMMAND_PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"\bprisma\s+(migrate|db\s+push|db\s+seed)\b",
        r"\bdrizzle-kit\b",
        r"\balembic\b",
        r"\brails\s+db:",
        r"\btypeorm\b",
        r"\bknex\b",
        r"\bsequelize\b",
        r"\bsqlx\s+migrate\b",
        r"\batlas\s+migrate\b",
        r"\bsupabase\s+db\b",
        r"\b(psql|sqlite3|pg_restore|dropdb)\b",
        r"(?i)\b(DROP\s+TABLE|DROP\s+DATABASE|TRUNCATE|DELETE\s+FROM)\b",
        r"\brm\s+(?:-[a-zA-Z]*[rf]|--recursive\b|--force\b)",
        r"\bgit\s+(?:reset\s+--hard|clean\s+-[a-zA-Z]*[fd])",
    ])
    .unwrap_or_else(|_| RegexSet::empty())
});

pub fn is_risky_command(cmd: &str) -> bool {
    RISKY_COMMAND_PATTERNS.is_match(cmd)
}

pub fn read_stdin_json_bounded() -> Result<Value> {
    let stdin = std::io::stdin();
    let mut handle = stdin.lock().take((MAX_HOOK_STDIN_BYTES + 1) as u64);
    let mut buf = Vec::new();
    handle
        .read_to_end(&mut buf)
        .context("failed to read hook stdin payload")?;
    if buf.len() > MAX_HOOK_STDIN_BYTES {
        bail!("hook stdin payload exceeded {MAX_HOOK_STDIN_BYTES} byte limit");
    }
    let val: Value = serde_json::from_slice(&buf).context("invalid hook JSON payload on stdin")?;
    Ok(val)
}

pub fn resolve_abs_exe_cmd() -> Result<String> {
    let exe = std::env::current_exe().context("failed to resolve unwipe executable path")?;
    let canon = fs::canonicalize(&exe).unwrap_or(exe);
    let s = canon.to_str().with_context(|| {
        format!(
            "non-UTF-8 unwipe executable path is unsupported: {}",
            canon.display()
        )
    })?;
    if s.chars().any(char::is_whitespace) || s.contains('\'') || s.contains('"') {
        Ok(format!("'{}'", s.replace('\'', "'\\''")))
    } else {
        Ok(s.to_string())
    }
}

pub fn extract_shell_command(payload: &Value) -> Option<&str> {
    payload
        .get("tool_input")
        .and_then(|v| v.get("command").or_else(|| v.get("cmd")))
        .or_else(|| payload.get("args").and_then(|v| v.get("command")))
        .or_else(|| payload.get("input").and_then(|v| v.get("command")))
        .or_else(|| payload.get("command"))
        .and_then(Value::as_str)
}

fn truncate_auto_message(cmd: &str) -> String {
    let collapsed: String = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = collapsed.chars().take(64).collect();
    if collapsed.chars().count() > 64 {
        format!("auto: {clipped}...")
    } else {
        format!("auto: {clipped}")
    }
}

fn is_unwipe_hook_command(cmd: &str) -> bool {
    let Some((exe_raw, sub_rest)) = cmd.split_once(" hook ") else {
        return false;
    };
    let is_unwipe_sub = sub_rest.starts_with("run ")
        || sub_rest == "worktree-create"
        || sub_rest.starts_with("worktree-create ")
        || sub_rest == "worktree-remove"
        || sub_rest.starts_with("worktree-remove ");
    if !is_unwipe_sub {
        return false;
    }

    let trimmed = exe_raw.trim();
    let unquoted = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(trimmed);
    let base = unquoted.rsplit(['/', '\\']).next().unwrap_or("");
    base == "unwipe" || base.eq_ignore_ascii_case("unwipe.exe")
}

pub fn resolve_project_dir_with(
    payload: &Value,
    env_vars: &[&str],
    env_first: bool,
) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let payload_cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    let env_dirs = env_vars.iter().filter_map(|var| {
        std::env::var(var)
            .ok()
            .filter(|dir| !dir.trim().is_empty())
            .map(PathBuf::from)
    });

    if env_first {
        candidates.extend(env_dirs);
        if let Some(dir) = payload_cwd {
            candidates.push(dir);
        }
    } else {
        if let Some(dir) = payload_cwd {
            candidates.push(dir);
        }
        candidates.extend(env_dirs);
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }

    for candidate in &candidates {
        if let Some(root) = find_initialized_root(candidate) {
            return Ok(root);
        }
    }

    candidates
        .into_iter()
        .next()
        .context("failed to determine current directory")
}

/// Idempotently merge a hook entry `{ matcher?, hooks: [{ type: "command", command }] }`
/// into `<settings>.hooks.<event>`, removing prior `unwipe` entries without clobbering any user hooks.
pub fn upsert_hook_event(
    settings: &mut Value,
    event: &str,
    matcher: Option<&str>,
    command: &str,
) -> Result<()> {
    let root_obj = settings
        .as_object_mut()
        .context("hook settings file root must be a JSON object")?;
    let hooks_val = root_obj
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks_obj = hooks_val
        .as_object_mut()
        .context("'hooks' field in settings file must be a JSON object")?;
    let event_val = hooks_obj
        .entry(event)
        .or_insert_with(|| Value::Array(Vec::new()));
    let event_arr = event_val
        .as_array_mut()
        .with_context(|| format!("'hooks.{event}' in settings file must be a JSON array"))?;

    // Remove previous unwipe entries while leaving all pre-existing user hooks intact.
    event_arr.retain_mut(|group| {
        let Some(obj) = group.as_object_mut() else {
            return true;
        };
        let Some(inner_arr) = obj.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = inner_arr.len();
        inner_arr.retain(|entry| {
            let is_ours = entry
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(is_unwipe_hook_command);
            !is_ours
        });
        let removed_any = inner_arr.len() < before;
        !(removed_any && inner_arr.is_empty())
    });

    let mut new_group = Map::new();
    if let Some(m) = matcher {
        new_group.insert("matcher".to_string(), Value::String(m.to_string()));
    }
    new_group.insert(
        "hooks".to_string(),
        json!([{
            "type": "command",
            "command": command,
        }]),
    );
    event_arr.push(Value::Object(new_group));

    Ok(())
}

pub fn load_json_object(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(Value::Object(Map::new()));
    }
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let val: Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse {}", path.display()))?;
    if !val.is_object() {
        bail!("{} must contain a JSON object", path.display());
    }
    Ok(val)
}

pub fn save_json_atomic(path: &Path, val: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(val).context("failed to serialize hook JSON")?;
    bytes.push(b'\n');
    atomic_write_bytes(path, &bytes, true, Some(0o644))
}

#[derive(Debug, Clone)]
pub struct InstallReport {
    pub files: Vec<PathBuf>,
    pub notes: Vec<String>,
}

pub fn install_hooks(
    root: &Path,
    target: InstallTarget,
    shared: bool,
    strict: bool,
) -> Result<InstallReport> {
    let canonical_root = fs::canonicalize(root)
        .with_context(|| format!("failed to canonicalize {}", root.display()))?;
    let exe = resolve_abs_exe_cmd()?;
    let mut files = Vec::new();
    let mut notes = Vec::new();

    match target {
        InstallTarget::Claude => {
            files.push(claude::install(&canonical_root, &exe, shared, strict)?);
        }
        InstallTarget::Gemini => {
            let (path, note) = gemini::install(&canonical_root, &exe, strict)?;
            files.push(path);
            notes.push(note);
        }
        InstallTarget::Codex => {
            let (path, note) = codex::install(&canonical_root, &exe, strict)?;
            files.push(path);
            notes.push(note);
        }
        InstallTarget::All => {
            files.push(claude::install(&canonical_root, &exe, shared, strict)?);
            let (g_path, g_note) = gemini::install(&canonical_root, &exe, strict)?;
            files.push(g_path);
            notes.push(g_note);
            let (c_path, c_note) = codex::install(&canonical_root, &exe, strict)?;
            files.push(c_path);
            notes.push(c_note);
        }
    }

    Ok(InstallReport { files, notes })
}

/// Shared pre-tool hook runner. `stdout` stays empty for Claude/Codex and strictly `{}` for Gemini.
pub fn run_pre_tool_hook(harness: Harness, strict: bool) -> Result<()> {
    let emit_empty_json = matches!(harness, Harness::Gemini);

    let outcome: Result<()> = (|| {
        let payload = read_stdin_json_bounded()?;
        let Some(cmd) = extract_shell_command(&payload) else {
            return Ok(());
        };
        if !is_risky_command(cmd) {
            return Ok(());
        }

        let project_dir = match harness {
            Harness::Gemini => {
                resolve_project_dir_with(&payload, &["GEMINI_PROJECT_DIR", "GEMINI_CWD"], true)?
            }
            Harness::Claude => resolve_project_dir_with(&payload, &["CLAUDE_PROJECT_DIR"], false)?,
            Harness::Codex => resolve_project_dir_with(&payload, &["CODEX_PROJECT_DIR"], false)?,
        };

        let msg = truncate_auto_message(cmd);
        let snap = snap_workspace(&project_dir, Some(msg), "hook")?;
        eprintln!(
            "unwipe hook captured snapshot {} ({} files) before risky command",
            snap.manifest.id,
            snap.manifest.files.len()
        );
        Ok(())
    })();

    if emit_empty_json {
        println!("{{}}");
    }

    match outcome {
        Ok(()) => Ok(()),
        Err(err) => {
            let reason = format!("unwipe hook failed: {err:#}");
            if strict {
                Err(UnwipeError::HookBlocked { code: 2, reason }.into())
            } else {
                eprintln!("warning: {reason} (failing open)");
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_risky_and_safe_commands() {
        for risky in [
            "npx prisma migrate reset --force",
            "prisma db push",
            "prisma db seed",
            "npx drizzle-kit push",
            "alembic upgrade head",
            "bundle exec rails db:migrate",
            "npx typeorm migration:run",
            "npx knex migrate:latest",
            "npx sequelize db:migrate",
            "sqlx migrate run",
            "atlas migrate apply",
            "supabase db reset",
            "psql -d app -c 'SELECT 1'",
            "sqlite3 dev.db '.tables'",
            "pg_restore backup.dump",
            "dropdb app_dev",
            "echo 'DROP TABLE users;' | cat",
            "DELETE FROM sessions",
            "TRUNCATE TABLE logs",
            "rm -rf ./dist",
            "rm -f file.txt",
            "git reset --hard HEAD~1",
            "git clean -fd",
        ] {
            assert!(is_risky_command(risky), "expected risky: {risky}");
        }

        for safe in [
            "ls -la",
            "git status",
            "git diff HEAD",
            "cargo test --workspace",
            "npm run build",
            "cat .env",
            "echo hello",
        ] {
            assert!(!is_risky_command(safe), "expected safe: {safe}");
        }
    }

    #[test]
    fn upserts_hooks_preserving_existing_user_hooks_and_deduplicating() {
        let mut settings = json!({
            "permissions": { "allow": ["Bash(git status)"] },
            "hooks": {
                "SessionStart": [
                    { "hooks": [{ "type": "command", "command": "ponytail session_start" }] }
                ],
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": "user-custom-lint" }]
                    },
                    {
                        "matcher": "Bash",
                        "hooks": [{ "type": "command", "command": "/old/bin/unwipe hook run claude" }]
                    }
                ]
            }
        });

        upsert_hook_event(
            &mut settings,
            "PreToolUse",
            Some("Bash"),
            "/new/bin/unwipe hook run claude --strict",
        )
        .unwrap();
        // Repeat call must remain idempotent.
        upsert_hook_event(
            &mut settings,
            "PreToolUse",
            Some("Bash"),
            "/new/bin/unwipe hook run claude --strict",
        )
        .unwrap();

        assert_eq!(settings["permissions"]["allow"][0], "Bash(git status)");
        assert_eq!(
            settings["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            "ponytail session_start"
        );
        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["hooks"][0]["command"], "user-custom-lint");
        assert_eq!(
            pre[1]["hooks"][0]["command"],
            "/new/bin/unwipe hook run claude --strict"
        );
    }

    #[test]
    fn preserves_unrelated_hook_run_commands_during_upsert() {
        let mut settings = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Bash",
                        "hooks": [
                            { "type": "command", "command": "/usr/local/bin/mytool hook run lint" },
                            { "type": "command", "command": "/usr/local/bin/not-unwipe hook run lint" },
                            { "type": "command", "command": "'/opt/my tools/unwipe' hook run claude" }
                        ]
                    }
                ]
            }
        });

        upsert_hook_event(
            &mut settings,
            "PreToolUse",
            Some("Bash"),
            "/usr/local/bin/unwipe hook run claude",
        )
        .unwrap();

        let pre = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        let preserved = pre[0]["hooks"].as_array().unwrap();
        assert_eq!(preserved.len(), 2);
        assert_eq!(
            preserved[0]["command"],
            "/usr/local/bin/mytool hook run lint"
        );
        assert_eq!(
            preserved[1]["command"],
            "/usr/local/bin/not-unwipe hook run lint"
        );
        assert_eq!(
            pre[1]["hooks"][0]["command"],
            "/usr/local/bin/unwipe hook run claude"
        );
        assert!(is_unwipe_hook_command(
            "C:\\Tools\\unwipe.EXE hook run codex --strict"
        ));
    }
}

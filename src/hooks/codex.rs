use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::hooks::{load_json_object, save_json_atomic, upsert_hook_event};

pub fn install(root: &Path, abs_exe: &str, strict: bool) -> Result<(PathBuf, String)> {
    let hooks_path = root.join(".codex").join("hooks.json");
    let mut settings = load_json_object(&hooks_path)?;
    let strict_flag = if strict { " --strict" } else { "" };

    upsert_hook_event(
        &mut settings,
        "PreToolUse",
        Some("Bash"),
        &format!("{abs_exe} hook run codex{strict_flag}"),
    )?;

    save_json_atomic(&hooks_path, &settings)?;
    Ok((
        hooks_path,
        "Codex CLI: run `/hooks` inside Codex CLI to review and trust the hook hash (re-trust if the unwipe binary path changes).".to_string(),
    ))
}

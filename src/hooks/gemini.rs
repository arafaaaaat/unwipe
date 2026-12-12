use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::hooks::{load_json_object, save_json_atomic, upsert_hook_event};

pub fn install(root: &Path, abs_exe: &str, strict: bool) -> Result<(PathBuf, String)> {
    let settings_path = root.join(".gemini").join("settings.json");
    let mut settings = load_json_object(&settings_path)?;
    let strict_flag = if strict { " --strict" } else { "" };

    upsert_hook_event(
        &mut settings,
        "BeforeTool",
        Some("run_shell_command"),
        &format!("{abs_exe} hook run gemini{strict_flag}"),
    )?;

    save_json_atomic(&settings_path, &settings)?;
    Ok((
        settings_path,
        "Gemini CLI fingerprints project hooks and will prompt you to trust on first run."
            .to_string(),
    ))
}

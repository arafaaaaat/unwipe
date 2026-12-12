use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use serde_json::{Value, json};
use tempfile::TempDir;

use unwipe::config::init_project;
use unwipe::drivers::files::list_snapshots;
use unwipe::worktree::list_worktrees;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("git invocation");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_hook_with_stdin(
    cwd: &Path,
    args: &[&str],
    stdin_bytes: &[u8],
    envs: &[(&str, &str)],
) -> (Output, u128) {
    let start = Instant::now();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_unwipe"));
    cmd.args(args)
        .current_dir(cwd)
        .env_remove("CLAUDE_PROJECT_DIR")
        .env_remove("GEMINI_PROJECT_DIR")
        .env_remove("GEMINI_CWD")
        .env_remove("CODEX_PROJECT_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn unwipe hook");
    {
        let stdin = child.stdin.as_mut().expect("child stdin");
        stdin.write_all(stdin_bytes).expect("write stdin");
    }
    let output = child.wait_with_output().expect("wait hook");
    (output, start.elapsed().as_millis())
}

fn setup_initialized_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    fs::write(root.join("README.md"), "# hook test\n").expect("readme");
    git(root, &["add", "README.md"]);
    git(root, &["commit", "-m", "init"]);
    init_project(root).expect("init");
    dir
}

#[test]
fn safe_commands_skip_snapshot_under_25ms_and_risky_commands_snapshot() {
    let dir = setup_initialized_repo();
    let root = dir.path();

    // 1. Safe commands skip snapshotting and finish under 25ms (warm after binary load).
    for (harness, tool_name, cmd_str) in [
        ("claude", "Bash", "ls -la"),
        ("codex", "Bash", "git status"),
        ("gemini", "run_shell_command", "cargo test --workspace"),
    ] {
        let payload = serde_json::to_vec(&json!({
            "tool_name": tool_name,
            "tool_input": { "command": cmd_str },
            "cwd": root.to_string_lossy()
        }))
        .unwrap();

        let (out, elapsed_ms) = run_hook_with_stdin(root, &["hook", "run", harness], &payload, &[]);
        assert!(
            out.status.success(),
            "safe hook {harness} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        if harness == "gemini" {
            assert_eq!(stdout.trim(), "{}", "gemini stdout must be strictly {{}}");
        } else {
            assert!(
                stdout.is_empty(),
                "{harness} safe stdout must be empty, got: {stdout}"
            );
        }
        eprintln!("MEASURED_SAFE_HOOK_LATENCY ({harness} '{cmd_str}'): {elapsed_ms}ms");
        let max_ms = if cfg!(debug_assertions) { 150 } else { 25 };
        assert!(
            elapsed_ms < max_ms,
            "safe command hook for {harness} took {elapsed_ms}ms (>= {max_ms}ms)"
        );
    }

    assert!(list_snapshots(root).unwrap().snapshots.is_empty());

    // 2. Risky command triggers a snapshot.
    let risky_payload = serde_json::to_vec(&json!({
        "tool_name": "Bash",
        "tool_input": { "command": "npx prisma migrate reset --force" },
        "cwd": root.to_string_lossy()
    }))
    .unwrap();
    let (out, _) = run_hook_with_stdin(root, &["hook", "run", "claude"], &risky_payload, &[]);
    assert!(out.status.success());
    assert!(out.stdout.is_empty());

    let idx = list_snapshots(root).unwrap();
    assert_eq!(idx.snapshots.len(), 1);
    assert_eq!(idx.snapshots[0].trigger, "hook");
    assert!(
        idx.snapshots[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("npx prisma migrate reset --force")
    );
}

#[test]
fn malformed_stdin_gemini_stdout_contract_and_codex_strict_exit_2() {
    let dir = TempDir::new().expect("uninitialized tempdir");
    let root = dir.path();

    // Malformed stdin on Gemini must fail open (exit 0) and STILL emit strictly `{}` on stdout.
    let (g_bad, _) = run_hook_with_stdin(root, &["hook", "run", "gemini"], b"{not valid json", &[]);
    assert_eq!(g_bad.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&g_bad.stdout).trim(), "{}");

    // Gemini resolves project root via GEMINI_PROJECT_DIR when cwd is omitted.
    let repo = setup_initialized_repo();
    let g_risky = serde_json::to_vec(&json!({
        "tool_name": "run_shell_command",
        "tool_input": { "command": "rm -rf ./dist" }
    }))
    .unwrap();
    let (g_ok, _) = run_hook_with_stdin(
        root,
        &["hook", "run", "gemini"],
        &g_risky,
        &[("GEMINI_PROJECT_DIR", &repo.path().to_string_lossy())],
    );
    assert_eq!(g_ok.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&g_ok.stdout).trim(), "{}");
    assert_eq!(list_snapshots(repo.path()).unwrap().snapshots.len(), 1);

    // Fail-open Gemini on uninitialized directory with risky command emits `{}` and exits 0.
    let (g_uninit, _) = run_hook_with_stdin(root, &["hook", "run", "gemini"], &g_risky, &[]);
    assert_eq!(g_uninit.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&g_uninit.stdout).trim(), "{}");

    // Codex --strict failure on uninitialized repo exits 2 with non-empty stderr and empty stdout.
    let c_risky = serde_json::to_vec(&json!({
        "tool_name": "Bash",
        "tool_input": { "command": "psql -c 'DROP TABLE users;'" },
        "cwd": root.to_string_lossy()
    }))
    .unwrap();
    let (c_strict, _) =
        run_hook_with_stdin(root, &["hook", "run", "codex", "--strict"], &c_risky, &[]);
    assert_eq!(c_strict.status.code(), Some(2));
    assert!(c_strict.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&c_strict.stderr).trim().is_empty());
    assert!(
        !root.join(".unwipe").exists(),
        "failing pre-tool hook on uninitialized directory must not create .unwipe/"
    );
}

#[test]
fn subdirectory_hook_finds_repo_root_without_creating_nested_unwipe() {
    let dir = setup_initialized_repo();
    let root = dir.path();
    let sub = root.join("apps/web");
    fs::create_dir_all(&sub).expect("create apps/web");
    fs::write(sub.join("schema.prisma"), "// prisma schema\n").expect("write schema");

    let payload = serde_json::to_vec(&json!({
        "tool_name": "Bash",
        "tool_input": { "command": "npx prisma migrate reset --force" },
        "cwd": sub.to_string_lossy()
    }))
    .unwrap();
    let (out, _) = run_hook_with_stdin(&sub, &["hook", "run", "claude"], &payload, &[]);
    assert!(
        out.status.success(),
        "subdirectory hook failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert!(
        !sub.join(".unwipe").exists(),
        "subdirectory hook must not create apps/web/.unwipe"
    );
    assert!(
        !root.join("apps/.unwipe").exists(),
        "subdirectory hook must not create apps/.unwipe"
    );
    assert_eq!(list_snapshots(root).unwrap().snapshots.len(), 1);
}

#[test]
fn claude_worktree_create_and_remove_contracts() {
    let dir = setup_initialized_repo();
    let root = dir.path();

    // 1. Success: prints strictly one absolute path to stdout (zero leaked git output).
    let create_payload = serde_json::to_vec(&json!({
        "name": "agent-hook-1",
        "cwd": root.to_string_lossy()
    }))
    .unwrap();
    let (create_out, _) =
        run_hook_with_stdin(root, &["hook", "worktree-create"], &create_payload, &[]);
    assert!(
        create_out.status.success(),
        "worktree-create failed: {}",
        String::from_utf8_lossy(&create_out.stderr)
    );
    let stdout_str = String::from_utf8_lossy(&create_out.stdout);
    let lines: Vec<&str> = stdout_str.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "WorktreeCreate must emit strictly 1 line to stdout, got: {stdout_str:?}"
    );
    let wt_path = Path::new(lines[0]);
    assert!(wt_path.is_absolute() && wt_path.is_dir());

    // 2. Fail-closed: invalid name `../evil` exits non-zero with empty stdout.
    let bad_payload = serde_json::to_vec(&json!({
        "name": "../evil",
        "cwd": root.to_string_lossy()
    }))
    .unwrap();
    let (bad_out, _) = run_hook_with_stdin(root, &["hook", "worktree-create"], &bad_payload, &[]);
    assert!(!bad_out.status.success());
    assert!(
        bad_out.stdout.is_empty(),
        "WorktreeCreate failure must emit empty stdout, got: {}",
        String::from_utf8_lossy(&bad_out.stdout)
    );
    assert!(!String::from_utf8_lossy(&bad_out.stderr).trim().is_empty());

    // 3. WorktreeRemove cleans up by `worktree_path`.
    let remove_payload = serde_json::to_vec(&json!({
        "worktree_path": lines[0]
    }))
    .unwrap();
    let (rm_out, _) =
        run_hook_with_stdin(wt_path, &["hook", "worktree-remove"], &remove_payload, &[]);
    assert!(
        rm_out.status.success(),
        "worktree-remove failed: {}",
        String::from_utf8_lossy(&rm_out.stderr)
    );
    assert!(rm_out.stdout.is_empty());
    assert!(!wt_path.exists());
    assert!(list_worktrees(root).unwrap().is_empty());

    // 4. WorktreeRemove after worktree dir was already deleted, with NO cwd and NO CLAUDE_PROJECT_DIR.
    let create_2 = serde_json::to_vec(&json!({
        "name": "deleted-before-hook",
        "cwd": root.to_string_lossy()
    }))
    .unwrap();
    let (create_2_out, _) = run_hook_with_stdin(root, &["hook", "worktree-create"], &create_2, &[]);
    assert!(create_2_out.status.success());
    let wt2_line = String::from_utf8_lossy(&create_2_out.stdout)
        .trim()
        .to_string();
    let wt2_path = Path::new(&wt2_line);
    assert!(wt2_path.is_dir());
    fs::remove_dir_all(wt2_path).expect("simulate external deletion of worktree dir");

    let unrelated_cwd = TempDir::new().expect("unrelated tempdir");
    let rm_2_payload = serde_json::to_vec(&json!({
        "worktree_path": wt2_line
    }))
    .unwrap();
    let (rm_2_out, _) = run_hook_with_stdin(
        unrelated_cwd.path(),
        &["hook", "worktree-remove"],
        &rm_2_payload,
        &[],
    );
    assert!(
        rm_2_out.status.success(),
        "worktree-remove after folder deletion failed: {}",
        String::from_utf8_lossy(&rm_2_out.stderr)
    );
    assert!(rm_2_out.stdout.is_empty());
    assert!(list_worktrees(root).unwrap().is_empty());
}

#[test]
fn hook_install_writes_abs_exe_preserves_existing_hooks_and_is_idempotent() {
    let dir = setup_initialized_repo();
    let root = dir.path();

    // Seed pre-existing Ponytail / user hooks in .claude/settings.local.json
    fs::create_dir_all(root.join(".claude")).unwrap();
    let local_claude = root.join(".claude/settings.local.json");
    fs::write(
        &local_claude,
        serde_json::to_string_pretty(&json!({
            "hooks": {
                "SessionStart": [
                    { "hooks": [{ "type": "command", "command": "ponytail session_start" }] }
                ],
                "UserPromptSubmit": [
                    { "hooks": [{ "type": "command", "command": "ponytail user_prompt_submit" }] }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Run `unwipe hook install all` twice to verify idempotency.
    for _ in 0..2 {
        let out = Command::new(env!("CARGO_BIN_EXE_unwipe"))
            .args(["hook", "install", "all"])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("hook install all");
        assert!(
            out.status.success(),
            "hook install failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let expected_exe = fs::canonicalize(env!("CARGO_BIN_EXE_unwipe")).unwrap();
    let expected_exe_str = expected_exe.to_string_lossy();

    // Claude defaulted to .claude/settings.local.json and preserved Ponytail hooks.
    assert!(!root.join(".claude/settings.json").exists());
    let claude_val: Value =
        serde_json::from_str(&fs::read_to_string(&local_claude).unwrap()).unwrap();
    assert_eq!(
        claude_val["hooks"]["SessionStart"][0]["hooks"][0]["command"],
        "ponytail session_start"
    );
    assert_eq!(
        claude_val["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"],
        "ponytail user_prompt_submit"
    );
    let claude_pre = claude_val["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(claude_pre.len(), 1);
    let claude_cmd = claude_pre[0]["hooks"][0]["command"].as_str().unwrap();
    assert!(claude_cmd.contains(expected_exe_str.as_ref()));
    assert!(claude_cmd.ends_with("hook run claude"));

    // Gemini settings
    let gemini_val: Value =
        serde_json::from_str(&fs::read_to_string(root.join(".gemini/settings.json")).unwrap())
            .unwrap();
    let gem_before = gemini_val["hooks"]["BeforeTool"].as_array().unwrap();
    assert_eq!(gem_before.len(), 1);
    assert_eq!(gem_before[0]["matcher"], "run_shell_command");
    assert!(
        gem_before[0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(expected_exe_str.as_ref())
    );

    // Codex hooks
    let codex_val: Value =
        serde_json::from_str(&fs::read_to_string(root.join(".codex/hooks.json")).unwrap()).unwrap();
    let codex_pre = codex_val["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(codex_pre.len(), 1);
    assert_eq!(codex_pre[0]["matcher"], "Bash");
    assert!(
        codex_pre[0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(expected_exe_str.as_ref())
    );

    // `--shared` writes Claude hooks to .claude/settings.json.
    let shared_out = Command::new(env!("CARGO_BIN_EXE_unwipe"))
        .args(["hook", "install", "claude", "--shared"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("hook install claude --shared");
    assert!(shared_out.status.success());
    assert!(root.join(".claude/settings.json").is_file());
}

#[test]
fn rejects_oversized_hook_stdin_over_1mib() {
    let dir = setup_initialized_repo();
    let root = dir.path();

    let oversized = vec![b'a'; 1_048_600];

    // Fail-open Gemini still emits strictly `{}` and exits 0.
    let (g_out, _) = run_hook_with_stdin(root, &["hook", "run", "gemini"], &oversized, &[]);
    assert_eq!(g_out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&g_out.stdout).trim(), "{}");
    assert!(String::from_utf8_lossy(&g_out.stderr).contains("1048576"));

    // Codex --strict exits 2 with non-empty stderr and empty stdout.
    let (c_out, _) =
        run_hook_with_stdin(root, &["hook", "run", "codex", "--strict"], &oversized, &[]);
    assert_eq!(c_out.status.code(), Some(2));
    assert!(c_out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&c_out.stderr).contains("1048576"));
}

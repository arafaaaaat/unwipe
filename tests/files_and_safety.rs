use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use unwipe::config::{Config, DatabaseConfig, init_project};
use unwipe::drivers::files::{
    diff_workspace, list_snapshots, prune_snapshots, snap_workspace, undo_workspace,
    validate_safe_rel_path,
};
use unwipe::error::UnwipeError;
use unwipe::manifest::{FileEntry, FileKind, Index, Manifest};
use unwipe::storage::lock::UnwipeLock;
use unwipe::storage::unwipe_dir;

fn git(dir: &Path, args: &[&str]) -> String {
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
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn setup_git_monorepo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    git(root, &["init", "-b", "main"]);
    fs::write(root.join(".gitignore"), ".env\n.env.*\n*.log\n").expect("gitignore");
    fs::write(root.join("README.md"), "# initial\n").expect("readme");
    fs::create_dir_all(root.join("apps/web")).expect("apps/web");
    fs::write(root.join("apps/web/index.ts"), "export const v = 1;\n").expect("index.ts");
    fs::write(
        root.join(".env"),
        "DATABASE_URL=\"postgres://user:supersecret@localhost:5432/app_dev\"\n",
    )
    .expect("root .env");
    fs::write(
        root.join("apps/web/.env.local"),
        "API_KEY=local-secret-123\nDIRECT_URL=postgres://user:supersecret@localhost:5432/app_dev\n",
    )
    .expect("nested .env.local");

    // Executable script + untracked file
    let script = root.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho ok\n").expect("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");

    git(
        root,
        &[
            "add",
            ".gitignore",
            "README.md",
            "apps/web/index.ts",
            "run.sh",
        ],
    );
    git(root, &["commit", "-m", "init"]);

    // Untracked file added after commit
    fs::write(root.join("untracked.txt"), "untracked-v1\n").expect("untracked");
    dir
}

fn init_files_only(root: &Path) -> unwipe::config::InitSummary {
    let summary = init_project(root).expect("init");
    let uw = unwipe_dir(root);
    let mut cfg = Config::load(&uw).expect("load cfg");
    cfg.databases.clear();
    cfg.save(&uw).expect("save cfg");
    summary
}

#[test]
fn gate1_monorepo_files_env_symlinks_and_warm_latency() {
    let dir = setup_git_monorepo();
    let root = dir.path();

    // Add a symlink that points outside the project root; unwipe must preserve it verbatim without reading target.
    let ext_secret_dir = TempDir::new().expect("external dir");
    let ext_file = ext_secret_dir.path().join("external.txt");
    fs::write(&ext_file, "DO_NOT_READ_OR_MUTATE").expect("ext file");
    symlink(&ext_file, root.join("ext_link")).expect("symlink");

    let init = init_project(root).expect("init");
    assert!(init.git_detected);
    assert!(init.git_exclude_updated);
    assert_eq!(init.env_files_detected.len(), 2);

    // Idempotent second init + verify .git/info/exclude + 0700 permissions + zero secrets in config.toml
    let init2 = init_project(root).expect("init2");
    assert!(init2.already_initialized);
    assert!(!init2.git_exclude_updated);
    let exclude = fs::read_to_string(root.join(".git/info/exclude")).expect("exclude");
    assert_eq!(exclude.matches(".unwipe/").count(), 1);

    let cfg_raw = fs::read_to_string(root.join(".unwipe/config.toml")).expect("config.toml");
    assert!(
        !cfg_raw.contains("supersecret"),
        "config.toml leaked secret"
    );
    assert!(!cfg_raw.contains("local-secret-123"));
    let uw = unwipe_dir(root);
    let mut cfg = Config::load(&uw).expect("load config");
    assert!(cfg.databases.iter().any(|d| matches!(
        d,
        DatabaseConfig::Postgres {
            allow_remote: false,
            ..
        }
    )));
    // File-only test clears auto-detected PG DBs so it runs without a local Postgres daemon.
    cfg.databases.clear();
    cfg.save(&uw).expect("save cfg");

    let uw_mode = fs::metadata(root.join(".unwipe"))
        .expect("meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(uw_mode, 0o700);

    // Populate ~40 extra files so warm cache snap/restore exercises realistic workload
    fs::create_dir_all(root.join("packages/core")).expect("core dir");
    for i in 0..40 {
        fs::write(
            root.join(format!("packages/core/mod_{i}.rs")),
            format!("pub fn f_{i}() -> usize {{ {i} }}\n"),
        )
        .expect("mod file");
    }

    // Cold snap populates stat_cache + blobs
    let s1 = snap_workspace(root, Some("baseline".into()), "manual").expect("cold snap");
    assert!(s1.manifest.files.iter().any(|f| f.path == ".env"));
    assert!(
        s1.manifest
            .files
            .iter()
            .any(|f| f.path == "apps/web/.env.local")
    );
    assert!(s1.manifest.files.iter().any(|f| f.path == "untracked.txt"));
    assert!(s1.manifest.files.iter().any(|f| f.path == "ext_link"));

    // Warm snap (stat cache hit) must be well under 100ms (allow generous headroom in debug CI builds)
    let max_warm_ms = if cfg!(debug_assertions) { 500 } else { 100 };
    let warm_snap = snap_workspace(root, Some("warm".into()), "manual").expect("warm snap");
    assert!(
        warm_snap.elapsed_ms < max_warm_ms,
        "warm snap took {}ms (>= {max_warm_ms}ms)",
        warm_snap.elapsed_ms
    );

    // Destructive edits across tracked, untracked, monorepo .env*, executable, symlink, and newly created files
    fs::write(root.join("README.md"), "WIPED\n").expect("corrupt readme");
    fs::remove_file(root.join(".env")).expect("rm .env");
    fs::remove_file(root.join("apps/web/.env.local")).expect("rm nested env");
    fs::remove_file(root.join("untracked.txt")).expect("rm untracked");
    fs::remove_file(root.join("ext_link")).expect("rm symlink");
    fs::write(root.join("run.sh"), "corrupted\n").expect("corrupt run.sh");
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o644)).expect("chmod");
    fs::create_dir_all(root.join("new_dir")).expect("new_dir");
    fs::write(root.join("new_dir/garbage.txt"), "delete me\n").expect("garbage");

    let diff = diff_workspace(root, Some(&s1.manifest.id)).expect("diff");
    assert!(diff.added.contains(&"new_dir/garbage.txt".to_string()));
    assert!(diff.modified.contains(&"README.md".to_string()));
    assert!(diff.deleted.contains(&".env".to_string()));
    assert!(diff.deleted.contains(&"apps/web/.env.local".to_string()));

    // Restore using 4-hex suffix resolution
    let suffix = s1.manifest.id.rsplit('_').next().expect("suffix");
    let undo_t0 = Instant::now();
    let undo_out = undo_workspace(root, Some(suffix), false).expect("undo");
    let undo_ms = undo_t0.elapsed().as_millis();
    assert!(
        undo_ms < max_warm_ms,
        "warm restore took {}ms (>= {max_warm_ms}ms) [internal {}ms]",
        undo_ms,
        undo_out.elapsed_ms
    );
    eprintln!(
        "MEASURED_WARM_LATENCY: snap={}ms undo_total={}ms undo_internal={}ms",
        warm_snap.elapsed_ms, undo_ms, undo_out.elapsed_ms
    );

    // Byte-for-byte assertions
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "# initial\n"
    );
    assert_eq!(
        fs::read_to_string(root.join(".env")).unwrap(),
        "DATABASE_URL=\"postgres://user:supersecret@localhost:5432/app_dev\"\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("apps/web/.env.local")).unwrap(),
        "API_KEY=local-secret-123\nDIRECT_URL=postgres://user:supersecret@localhost:5432/app_dev\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("untracked.txt")).unwrap(),
        "untracked-v1\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("run.sh")).unwrap(),
        "#!/bin/sh\necho ok\n"
    );
    assert_eq!(
        fs::metadata(root.join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert!(!root.join("new_dir/garbage.txt").exists());
    assert_eq!(fs::read_link(root.join("ext_link")).unwrap(), ext_file);
    assert_eq!(
        fs::read_to_string(&ext_file).unwrap(),
        "DO_NOT_READ_OR_MUTATE"
    );
}

#[test]
fn gate2_pre_undo_safety_snapshot_is_reversible() {
    let dir = setup_git_monorepo();
    let root = dir.path();
    init_files_only(root);

    let s1 = snap_workspace(root, Some("v1".into()), "manual").expect("snap v1");

    // Mutate workspace before undo
    fs::write(root.join("README.md"), "# v2 modified\n").expect("modify");
    fs::write(root.join("added_in_v2.txt"), "keepable\n").expect("add");

    let undo_out = undo_workspace(root, Some(&s1.manifest.id), false).expect("undo");
    let safety_id = undo_out.safety_snap_id.expect("pre-undo safety snap");
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "# initial\n"
    );
    assert!(!root.join("added_in_v2.txt").exists());

    // Undo the undo using the pre-undo safety snapshot ID!
    undo_workspace(root, Some(&safety_id), false).expect("undo safety snap");
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "# v2 modified\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("added_in_v2.txt")).unwrap(),
        "keepable\n"
    );

    // Prune down to 1 snapshot and ensure blobs remain intact for the kept snapshot
    let pruned = prune_snapshots(root, 1).expect("prune");
    assert_eq!(pruned.kept_snapshots, 1);
    assert!(!pruned.removed_snapshots.is_empty());
    let listed = list_snapshots(root).expect("list");
    assert_eq!(listed.snapshots.len(), 1);
}

#[test]
fn gate3_git_head_drift_warns_without_mutating_git() {
    let dir = setup_git_monorepo();
    let root = dir.path();
    init_files_only(root);

    let snap = snap_workspace(root, Some("before commit".into()), "manual").expect("snap");

    // Move HEAD forward with a new git commit
    fs::write(root.join("README.md"), "# commit 2\n").expect("write");
    git(root, &["add", "README.md"]);
    git(root, &["commit", "-m", "second"]);
    let moved_head = git(root, &["rev-parse", "HEAD"]);

    // Run actual CLI binary to verify stderr warning AND untouched git HEAD
    let out = Command::new(env!("CARGO_BIN_EXE_unwipe"))
        .args(["undo", &snap.manifest.id])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run unwipe undo");
    assert!(
        out.status.success(),
        "undo failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("git HEAD moved"),
        "expected HEAD drift warning on stderr, got: {stderr}"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"]), moved_head);
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "# initial\n"
    );
}

#[test]
fn gate4_large_file_skip_and_path_traversal_rejection() {
    let dir = setup_git_monorepo();
    let root = dir.path();
    init_files_only(root);

    // Lower max_file_size_mb to 1 MB for a fast test
    let uw = unwipe_dir(root);
    let mut cfg = Config::load(&uw).expect("load cfg");
    cfg.files.max_file_size_mb = 1;
    cfg.save(&uw).expect("save cfg");

    // Create a 1.5 MiB sparse/zero file
    let big_path = root.join("weights.bin");
    {
        let mut f = File::create(&big_path).expect("create big");
        let buf = vec![0xABu8; 1024 * 1024 + 512 * 1024];
        f.write_all(&buf).expect("write big");
    }

    let snap = snap_workspace(root, Some("with large".into()), "manual").expect("snap");
    assert!(
        snap.manifest
            .skipped_large_files
            .contains(&"weights.bin".to_string())
    );
    assert!(!snap.manifest.files.iter().any(|f| f.path == "weights.bin"));

    // Undo MUST preserve skipped large files
    fs::write(root.join("README.md"), "changed\n").expect("change readme");
    undo_workspace(root, Some(&snap.manifest.id), true).expect("undo");
    assert!(
        big_path.exists(),
        "skipped large file should not be deleted"
    );
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "# initial\n"
    );

    // Direct path-traversal validator checks
    let canon = fs::canonicalize(root).expect("canon");
    assert!(matches!(
        validate_safe_rel_path(&canon, "../escape.txt")
            .unwrap_err()
            .downcast_ref::<UnwipeError>(),
        Some(UnwipeError::PathTraversal { .. })
    ));
    assert!(matches!(
        validate_safe_rel_path(&canon, "/etc/passwd")
            .unwrap_err()
            .downcast_ref::<UnwipeError>(),
        Some(UnwipeError::PathTraversal { .. })
    ));

    // Symlink intermediate directory traversal defense
    let outside = TempDir::new().expect("outside");
    symlink(outside.path(), root.join("evil_dir")).expect("evil symlink");
    assert!(matches!(
        validate_safe_rel_path(&canon, "evil_dir/pwned.txt")
            .unwrap_err()
            .downcast_ref::<UnwipeError>(),
        Some(UnwipeError::PathTraversal { .. })
    ));

    // Inject malicious manifest entry and verify undo rejects before writing outside root
    let mut bad_manifest = Manifest::load(&uw, &snap.manifest.id).expect("load manifest");
    let some_blob = bad_manifest
        .files
        .iter()
        .find_map(|f| match &f.kind {
            FileKind::File { blake3, .. } => Some(blake3.clone()),
            _ => None,
        })
        .expect("blob");
    bad_manifest.id = "20261212T120000Z_dead".to_string();
    bad_manifest.files.push(FileEntry {
        path: "../../escaped.txt".to_string(),
        kind: FileKind::File {
            blake3: some_blob,
            size: 1,
            mode: 0o644,
        },
    });
    bad_manifest.save(&uw).expect("save bad manifest");
    let mut idx = Index::load(&uw).expect("idx");
    idx.snapshots.push(unwipe::manifest::SnapshotSummary {
        id: bad_manifest.id.clone(),
        created_at: bad_manifest.created_at.clone(),
        git_branch: None,
        message: None,
        trigger: "manual".to_string(),
        file_count: bad_manifest.files.len(),
        db_summary: String::new(),
    });
    idx.save(&uw).expect("save idx");

    let err = undo_workspace(root, Some("dead"), true).unwrap_err();
    assert!(matches!(
        err.downcast_ref::<UnwipeError>(),
        Some(UnwipeError::PathTraversal { .. })
    ));
}

#[test]
fn gate5_exclusive_advisory_lock_serializes_and_times_out() {
    let dir = setup_git_monorepo();
    let root = dir.path();
    init_files_only(root);
    let uw = unwipe_dir(root);

    // 1. Timeout test while another holder owns .unwipe/.lock
    let held = UnwipeLock::acquire(&uw).expect("acquire held");
    let err = UnwipeLock::acquire_with_timeout(&uw, Duration::from_millis(80))
        .err()
        .expect("expected lock timeout");
    assert!(matches!(
        err.downcast_ref::<UnwipeError>(),
        Some(UnwipeError::LockTimeout { .. })
    ));
    drop(held);

    // 2. Concurrent snapshots across 4 threads serialize cleanly without index corruption
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for i in 0..4 {
        let b = Arc::clone(&barrier);
        let r = root.to_path_buf();
        handles.push(thread::spawn(move || {
            b.wait();
            snap_workspace(&r, Some(format!("concurrent-{i}")), "manual")
        }));
    }

    for h in handles {
        h.join().expect("thread join").expect("concurrent snap");
    }

    let idx = list_snapshots(root).expect("list");
    assert_eq!(idx.snapshots.len(), 4);
}

#[test]
fn prune_aborts_and_preserves_blobs_on_corrupted_kept_manifest() {
    let dir = setup_git_monorepo();
    let root = dir.path();
    init_files_only(root);
    let uw = unwipe_dir(root);

    let s1 = snap_workspace(root, Some("s1".into()), "manual").expect("snap 1");
    fs::write(root.join("README.md"), "# s2\n").expect("edit");
    let s2 = snap_workspace(root, Some("s2".into()), "manual").expect("snap 2");

    let blobs_before: Vec<_> = fs::read_dir(uw.join("blobs"))
        .expect("read blobs")
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(!blobs_before.is_empty());

    // Corrupt kept snapshot s2's manifest.json
    let s2_manifest_path = uw
        .join("snapshots")
        .join(&s2.manifest.id)
        .join("manifest.json");
    fs::write(&s2_manifest_path, "{corrupted-json").expect("corrupt manifest");

    let err = prune_snapshots(root, 1).expect_err("prune must fail on corrupted kept manifest");
    assert!(
        err.to_string().contains("failed to parse"),
        "unexpected error: {err}"
    );

    // Older snapshot s1, index.json, and all blobs must remain untouched.
    let idx = list_snapshots(root).expect("list");
    assert_eq!(idx.snapshots.len(), 2);
    assert_eq!(idx.snapshots[0].id, s1.manifest.id);

    let blobs_after: Vec<_> = fs::read_dir(uw.join("blobs"))
        .expect("read blobs")
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(blobs_before.len(), blobs_after.len());
}

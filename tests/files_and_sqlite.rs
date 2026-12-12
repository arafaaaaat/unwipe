use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::Instant;

use rusqlite::Connection;
use tempfile::TempDir;

use unwipe::config::{Config, DatabaseConfig, init_project};
use unwipe::drivers::files::{
    diff_workspace, list_snapshots, prune_snapshots, snap_workspace, undo_workspace,
};
use unwipe::manifest::Index;
use unwipe::storage::unwipe_dir;

fn setup_wal_db(db_path: &std::path::Path) -> Connection {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent).expect("create db parent");
    }
    let conn = Connection::open(db_path).expect("open sqlite");
    let mode: String = conn
        .query_row("PRAGMA journal_mode=WAL;", [], |r| r.get(0))
        .expect("set WAL");
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    conn.execute_batch(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL);
         CREATE TABLE audit (id INTEGER PRIMARY KEY, note TEXT NOT NULL);",
    )
    .expect("create tables");

    let tx = conn.unchecked_transaction().expect("tx");
    {
        let mut stmt = tx
            .prepare("INSERT INTO users (id, email) VALUES (?1, ?2)")
            .expect("prepare");
        for i in 0..10_000_i64 {
            stmt.execute((i, format!("user_{i}@example.com")))
                .expect("insert user");
        }
    }
    tx.execute("INSERT INTO audit (id, note) VALUES (1, 'seed')", [])
        .expect("insert audit");
    tx.commit().expect("commit");
    conn
}

#[test]
fn wal_live_connection_drop_table_diff_and_undo() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    fs::write(root.join(".gitignore"), ".env\n").expect("gitignore");
    fs::write(root.join(".env"), "API_KEY=secret-wal-test\n").expect(".env");

    let db_path = root.join("prisma/dev.db");
    // Keep this WAL connection open across snap and destructive mutation.
    let live_conn = setup_wal_db(&db_path);
    assert!(root.join("prisma/dev.db-wal").exists());

    let init = init_project(root).expect("init");
    assert_eq!(init.databases_detected, 1);

    // Run `unwipe snap` in a separate process while `live_conn` holds the WAL lock in this process.
    let snap_t0 = Instant::now();
    let snap_out = Command::new(env!("CARGO_BIN_EXE_unwipe"))
        .args(["snap", "10k users"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run unwipe snap");
    let snap_ms = snap_t0.elapsed().as_millis();
    assert!(
        snap_out.status.success(),
        "snap failed: {}",
        String::from_utf8_lossy(&snap_out.stderr)
    );

    let uw = unwipe_dir(root);
    let idx = Index::load(&uw).expect("load index");
    let snap_id = idx.snapshots.last().expect("snap entry").id.clone();
    let manifest = unwipe::manifest::Manifest::load(&uw, &snap_id).expect("load manifest");
    assert_eq!(manifest.databases.len(), 1);
    assert_eq!(
        manifest.databases[0].tables.get("users").copied(),
        Some(10_000)
    );

    // Ensure files.rs excluded the .db and its -wal/-shm sidecars from blobs & file entries.
    assert!(!manifest.files.iter().any(|f| f.path.contains("dev.db")));
    let db_hash = blake3::hash(&fs::read(&db_path).expect("read db"))
        .to_hex()
        .to_string();
    assert!(
        !uw.join("blobs").join(&db_hash).exists(),
        "files.rs must not raw-copy .db into .unwipe/blobs"
    );

    // Destructive mutation through the live open connection + delete .env.
    live_conn
        .execute_batch(
            "DROP TABLE users; CREATE TABLE rogue (x INTEGER); INSERT INTO rogue VALUES (42);",
        )
        .expect("drop table");
    fs::remove_file(root.join(".env")).expect("remove .env");

    // Verify `unwipe diff` reports deleted .env and exact dropped/added tables & row counts.
    let diff_out = Command::new(env!("CARGO_BIN_EXE_unwipe"))
        .args(["diff", &snap_id])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run unwipe diff");
    assert!(
        diff_out.status.success(),
        "diff failed: {}",
        String::from_utf8_lossy(&diff_out.stderr)
    );
    let diff_stdout = String::from_utf8_lossy(&diff_out.stdout);
    assert!(
        diff_stdout.contains("- .env"),
        "diff missing .env: {diff_stdout}"
    );
    assert!(
        diff_stdout.contains("- table users (10000 rows)"),
        "diff missing dropped users table: {diff_stdout}"
    );
    assert!(
        diff_stdout.contains("+ table rogue (1 rows)"),
        "diff missing added rogue table: {diff_stdout}"
    );

    // Run `unwipe undo` binary to verify CLI stderr WAL/SHM notice and end-to-end restore.
    let undo_t0 = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_unwipe"))
        .args(["undo", &snap_id])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run unwipe undo");
    let undo_ms = undo_t0.elapsed().as_millis();
    assert!(
        out.status.success(),
        "undo failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("WAL/SHM sidecars"),
        "expected WAL/SHM stderr notice on Unix, got: {stderr}"
    );
    eprintln!(
        "MEASURED_SQLITE_LATENCY: snap_cli={}ms undo_cli={}ms\nSNAP_OUT: {}\nUNDO_OUT: {}",
        snap_ms,
        undo_ms,
        String::from_utf8_lossy(&snap_out.stdout).trim(),
        String::from_utf8_lossy(&out.stdout).trim()
    );

    assert!(!root.join("prisma/dev.db-wal").exists());
    assert!(!root.join("prisma/dev.db-shm").exists());

    drop(live_conn);

    // Fresh connection sees all 10,000 rows, no rogue table, and restored .env.
    let check_conn = Connection::open(&db_path).expect("reopen db");
    let count: i64 = check_conn
        .query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))
        .expect("count users");
    assert_eq!(count, 10_000);
    let rogue_exists: i64 = check_conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='rogue'",
            [],
            |r| r.get(0),
        )
        .expect("check rogue");
    assert_eq!(rogue_exists, 0);
    assert_eq!(
        fs::read_to_string(root.join(".env")).expect("read .env"),
        "API_KEY=secret-wal-test\n"
    );
}

#[test]
fn adversarial_quoted_tables_readonly_fallback_partial_cleanup_and_prune() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    let db1 = root.join("app.sqlite");
    {
        let conn = Connection::open(&db1).expect("open app.sqlite");
        conn.execute_batch(
            "CREATE TABLE \"user\"\"data; DROP TABLE x;\" (id INTEGER PRIMARY KEY);
             CREATE TABLE x (v TEXT);
             INSERT INTO \"user\"\"data; DROP TABLE x;\" VALUES (1), (2), (3);
             INSERT INTO x VALUES ('keep');",
        )
        .expect("seed weird table");
    }

    init_project(root).expect("init");
    let s1 = snap_workspace(root, Some("weird-table".into()), "manual").expect("snap s1");
    assert_eq!(
        s1.manifest.databases[0]
            .tables
            .get("user\"data; DROP TABLE x;")
            .copied(),
        Some(3)
    );
    assert_eq!(s1.manifest.databases[0].tables.get("x").copied(), Some(1));

    // Drop weird table and verify diff + undo recover both tables cleanly.
    {
        let conn = Connection::open(&db1).expect("reopen");
        conn.execute("DROP TABLE \"user\"\"data; DROP TABLE x;\"", [])
            .expect("drop weird");
    }
    let diff = diff_workspace(root, Some(&s1.manifest.id)).expect("diff");
    assert_eq!(
        diff.sqlite_diffs[0].dropped_tables,
        vec![("user\"data; DROP TABLE x;".to_string(), 3)]
    );

    let undo = undo_workspace(root, Some(&s1.manifest.id), false).expect("undo");
    assert!(undo.safety_snap_id.is_some());
    {
        let conn = Connection::open(&db1).expect("verify");
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM \"user\"\"data; DROP TABLE x;\"",
                [],
                |r| r.get(0),
            )
            .expect("count restored weird table");
        assert_eq!(n, 3);
    }

    // Read-only DB file (0444) falls back to SQLITE_OPEN_READ_ONLY cleanly on snap.
    fs::set_permissions(&db1, fs::Permissions::from_mode(0o444)).expect("chmod 0444");
    let s_ro = snap_workspace(root, Some("readonly".into()), "manual").expect("snap readonly");
    assert_eq!(s_ro.manifest.databases.len(), 1);
    fs::set_permissions(&db1, fs::Permissions::from_mode(0o644)).expect("restore perms");

    // Partial failure cleanup: add a second configured SQLite DB that does not exist on disk.
    let uw = unwipe_dir(root);
    let mut cfg = Config::load(&uw).expect("load cfg");
    cfg.databases.push(DatabaseConfig::Sqlite {
        name: "missing_db".to_string(),
        path: "./missing.db".to_string(),
    });
    cfg.save(&uw).expect("save cfg");

    let snaps_before = list_snapshots(root).expect("list before").snapshots.len();
    let dir_count_before = fs::read_dir(uw.join("snapshots"))
        .expect("read snaps")
        .count();
    let err = snap_workspace(root, Some("should fail".into()), "manual")
        .expect_err("missing second DB must abort snap");
    assert!(err.to_string().contains("does not exist"));
    assert_eq!(
        list_snapshots(root).expect("list after").snapshots.len(),
        snaps_before
    );
    assert_eq!(
        fs::read_dir(uw.join("snapshots"))
            .expect("read snaps after")
            .count(),
        dir_count_before,
        "partial snapshot directory must be cleaned up on SQLite backup failure"
    );

    // Prune down to 1 snapshot and ensure pruned snapshots' sqlite/ directories are removed.
    let pruned = prune_snapshots(root, 1).expect("prune");
    assert_eq!(pruned.kept_snapshots, 1);
    for removed_id in &pruned.removed_snapshots {
        assert!(!uw.join("snapshots").join(removed_id).exists());
    }
}

#[test]
fn deleted_db_with_stale_wal_shm_sidecars_recovers_on_undo() {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    let db_path = root.join("data/app.db");
    fs::create_dir_all(db_path.parent().unwrap()).expect("mkdir data");
    {
        let conn = Connection::open(&db_path).expect("open db");
        conn.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY); INSERT INTO items VALUES (10), (20);",
        )
        .expect("seed items");
    }

    init_project(root).expect("init");
    let snap = snap_workspace(root, Some("before rm".into()), "manual").expect("snap");

    // Delete the .db file and leave stale dummy -wal and -shm sidecars behind.
    fs::remove_file(&db_path).expect("remove db");
    let wal_path = root.join("data/app.db-wal");
    let shm_path = root.join("data/app.db-shm");
    fs::write(&wal_path, b"stale-wal-bytes").expect("write stale wal");
    fs::write(&shm_path, b"stale-shm-bytes").expect("write stale shm");

    undo_workspace(root, Some(&snap.manifest.id), false).expect("undo deleted db");

    assert!(db_path.is_file(), "deleted .db must be restored");
    assert!(!wal_path.exists(), "stale -wal sidecar must be removed");
    assert!(!shm_path.exists(), "stale -shm sidecar must be removed");

    let conn = Connection::open(&db_path).expect("reopen restored db");
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
        .expect("count items");
    assert_eq!(count, 2);
}

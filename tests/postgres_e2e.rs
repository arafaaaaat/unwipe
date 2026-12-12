use std::fs;
use std::time::Duration;

use tempfile::TempDir;
use tokio_postgres::NoTls;

use unwipe::config::init_project;
use unwipe::drivers::files::{
    diff_workspace, list_snapshots, prune_snapshots, snap_workspace, undo_workspace,
};
use unwipe::drivers::pg_url::{
    parse_and_validate_pg_url, rewrite_url_database, sanitize_pg_db_name,
    validate_and_quote_generated_db,
};
use unwipe::drivers::postgres::terminate_and_wait;
use unwipe::manifest::Manifest;
use unwipe::storage::unwipe_dir;

async fn pg_connect(conn_str: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(conn_str, NoTls)
        .await
        .expect("connect to postgres");
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

#[test]
fn postgres_e2e_template_snap_drop_table_drop_db_undo_and_prune() {
    let Ok(base_url) = std::env::var("UNWIPE_TEST_PG_URL") else {
        eprintln!("skipping postgres_e2e (UNWIPE_TEST_PG_URL not set)");
        return;
    };
    if base_url.trim().is_empty() {
        eprintln!("skipping postgres_e2e (UNWIPE_TEST_PG_URL empty)");
        return;
    }

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let test_db = sanitize_pg_db_name(&format!("unwipe_e2e_{}", std::process::id()));
    let test_db_quoted = validate_and_quote_generated_db(&test_db).expect("quote test db");
    let maint_url = rewrite_url_database(&base_url, "postgres").expect("maint url");
    let target_url = rewrite_url_database(&base_url, &test_db).expect("target url");

    let maint_target = parse_and_validate_pg_url(&maint_url, false).expect("local maint");
    let target_parsed = parse_and_validate_pg_url(&target_url, false).expect("local target");
    let maint_conn_str = maint_target
        .to_tokio_postgres_conn_str(None)
        .expect("maint str");
    let target_conn_str = target_parsed
        .to_tokio_postgres_conn_str(None)
        .expect("target str");

    rt.block_on(async {
        let maint = pg_connect(&maint_conn_str).await;
        let _ = terminate_and_wait(&maint, &test_db, Duration::from_millis(2000)).await;
        maint
            .execute(&format!("DROP DATABASE IF EXISTS {test_db_quoted}"), &[])
            .await
            .expect("drop stale test db");
        maint
            .execute(&format!("CREATE DATABASE {test_db_quoted}"), &[])
            .await
            .expect("create test db");

        let db = pg_connect(&target_conn_str).await;
        db.batch_execute(
            "CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL);
             INSERT INTO users SELECT g, 'user_' || g FROM generate_series(1, 5000) AS g;
             CREATE TABLE \"audit\"\"log\" (id INT PRIMARY KEY);
             INSERT INTO \"audit\"\"log\" VALUES (1), (2);
             ANALYZE;",
        )
        .await
        .expect("seed postgres");
    });

    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    fs::write(
        root.join(".env"),
        format!("DATABASE_URL=\"{target_url}\"\n"),
    )
    .expect("write .env");

    let init = init_project(root).expect("init");
    assert_eq!(init.databases_detected, 1);

    // Hold an idle open connection to verify terminate_and_wait handles active clients.
    let idle_client = rt.block_on(pg_connect(&target_conn_str));

    let s1 = snap_workspace(root, Some("pg-baseline".into()), "manual").expect("pg snap");
    assert_eq!(s1.manifest.databases.len(), 1);
    let tmpl1 = s1
        .manifest
        .databases
        .first()
        .expect("s1 manifest should record main_pg database")
        .artifact
        .clone()
        .expect("s1 template_db artifact");

    // Mutate schema destructively + drop idle connection handle (was terminated by snap).
    drop(idle_client);
    rt.block_on(async {
        let db = pg_connect(&target_conn_str).await;
        db.batch_execute(
            "DROP TABLE users; CREATE TABLE rogue (x INT); INSERT INTO rogue VALUES (1);",
        )
        .await
        .expect("destructive sql");
    });

    let diff = diff_workspace(root, Some(&s1.manifest.id)).expect("diff");
    assert_eq!(diff.pg_diffs.len(), 1);
    let pg_diff = diff
        .pg_diffs
        .first()
        .expect("diff should contain main_pg entry");
    assert!(
        pg_diff
            .dropped_tables
            .iter()
            .any(|(t, rows)| t == "public.users" && *rows == 5000),
        "expected public.users (5000 rows) in dropped_tables, got: {:?}",
        pg_diff.dropped_tables
    );
    assert!(
        pg_diff
            .added_tables
            .iter()
            .any(|(t, rows)| t == "public.rogue" && *rows == 1),
        "expected public.rogue (1 row) in added_tables, got: {:?}",
        pg_diff.added_tables
    );

    // Re-open another idle client right before undo to verify session termination + < 500ms budget.
    let idle_client_2 = rt.block_on(pg_connect(&target_conn_str));
    let undo = undo_workspace(root, Some(&s1.manifest.id), false).expect("pg undo");
    drop(idle_client_2);
    assert!(
        undo.elapsed_ms < 500,
        "postgres undo took {}ms (>= 500ms)",
        undo.elapsed_ms
    );
    eprintln!(
        "MEASURED_PG_LATENCY: snap={}ms undo={}ms",
        s1.elapsed_ms, undo.elapsed_ms
    );

    rt.block_on(async {
        let db = pg_connect(&target_conn_str).await;
        let count: i64 = db
            .query_one("SELECT COUNT(*) FROM users", &[])
            .await
            .expect("count users")
            .get(0);
        assert_eq!(count, 5000);
        let audit_count: i64 = db
            .query_one("SELECT COUNT(*) FROM \"audit\"\"log\"", &[])
            .await
            .expect("count quoted table")
            .get(0);
        assert_eq!(audit_count, 2);
    });

    // Test DROP DATABASE recovery: pre-undo must skip the missing DB and restore recreates it.
    rt.block_on(async {
        let maint = pg_connect(&maint_conn_str).await;
        terminate_and_wait(&maint, &test_db, Duration::from_millis(2000))
            .await
            .expect("terminate");
        maint
            .execute(&format!("DROP DATABASE {test_db_quoted}"), &[])
            .await
            .expect("drop target db");
    });
    let drop_db_undo =
        undo_workspace(root, Some(&s1.manifest.id), false).expect("undo after DROP DATABASE");
    let uw = unwipe_dir(root);
    let drop_db_safety_id = drop_db_undo
        .safety_snap_id
        .expect("pre-undo safety snap should be created even after DROP DATABASE");
    let drop_db_safety_manifest =
        Manifest::load(&uw, &drop_db_safety_id).expect("load pre-undo safety manifest");
    assert!(
        drop_db_safety_manifest.databases.is_empty(),
        "pre-undo snapshot taken while target DB was dropped should skip missing DB, got: {:?}",
        drop_db_safety_manifest.databases
    );

    rt.block_on(async {
        let db = pg_connect(&target_conn_str).await;
        let count: i64 = db
            .query_one("SELECT COUNT(*) FROM users", &[])
            .await
            .expect("count after DROP DATABASE")
            .get(0);
        assert_eq!(count, 5000);
    });

    // Take a fresh snapshot of the recovered DB, then prune down to 1 snapshot and verify
    // older template DBs (including tmpl1) are dropped while the kept snapshot's template survives.
    let s_recovered =
        snap_workspace(root, Some("pg-recovered".into()), "manual").expect("snap recovered db");
    let kept_tmpl = s_recovered
        .manifest
        .databases
        .first()
        .expect("recovered snapshot should record main_pg database")
        .artifact
        .clone()
        .expect("recovered snapshot template_db artifact");

    let idx_before = list_snapshots(root).expect("list");
    assert!(idx_before.snapshots.len() >= 3);

    let pruned = prune_snapshots(root, 1).expect("prune");
    assert_eq!(pruned.kept_snapshots, 1);
    assert!(
        pruned.removed_pg_templates >= 2,
        "expected tmpl1 and earlier pre-undo template to be dropped, got {}",
        pruned.removed_pg_templates
    );

    rt.block_on(async {
        let maint = pg_connect(&maint_conn_str).await;
        let tmpl1_exists = maint
            .query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&tmpl1])
            .await
            .unwrap()
            .is_some();
        assert!(!tmpl1_exists, "pruned template {tmpl1} must be dropped");

        let kept_exists = maint
            .query_opt(
                "SELECT 1 FROM pg_database WHERE datname = $1",
                &[&kept_tmpl],
            )
            .await
            .unwrap()
            .is_some();
        assert!(kept_exists, "kept template {kept_tmpl} must survive prune");

        // Cleanup test databases created by E2E run.
        let _ = terminate_and_wait(&maint, &kept_tmpl, Duration::from_millis(2000)).await;
        let _ = maint
            .execute(
                &format!(
                    "DROP DATABASE IF EXISTS {}",
                    validate_and_quote_generated_db(&kept_tmpl).unwrap()
                ),
                &[],
            )
            .await;
        let _ = terminate_and_wait(&maint, &test_db, Duration::from_millis(2000)).await;
        let _ = maint
            .execute(&format!("DROP DATABASE IF EXISTS {test_db_quoted}"), &[])
            .await;
    });
}

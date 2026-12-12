use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use rusqlite::Connection;
use tempfile::TempDir;

use unwipe::config::{Config, DatabaseConfig, init_project};
use unwipe::worktree::{create_worktree, list_worktrees, remove_worktree};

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

fn setup_worktree_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    git(root, &["init", "-b", "main"]);
    fs::write(root.join(".gitignore"), ".env\n.env.*\nprisma/*.db*\n").expect("gitignore");
    fs::write(root.join("README.md"), "# main\n").expect("readme");
    fs::create_dir_all(root.join("apps/web")).expect("apps/web");
    fs::write(root.join("apps/web/app.ts"), "export const env = 'main';\n").expect("app.ts");

    // Monorepo .env* files (comments + quotes preserved across copies)
    fs::write(
        root.join(".env"),
        "# Root env\nAPI_TOKEN=\"root-token\"\nSQLITE_URL=\"file:./prisma/dev.db\"\n",
    )
    .expect(".env");
    fs::write(
        root.join("apps/web/.env.local"),
        "# Web local env\nNEXT_PUBLIC_NAME='web-app'\n",
    )
    .expect(".env.local");

    // Seed SQLite DB in WAL mode
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    let db_path = root.join("prisma/dev.db");
    {
        let conn = Connection::open(&db_path).expect("open sqlite");
        let _: String = conn
            .query_row("PRAGMA journal_mode=WAL;", [], |r| r.get(0))
            .expect("wal");
        conn.execute_batch(
            "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'seed-1'), (2, 'seed-2');",
        )
        .expect("seed sqlite");
    }

    git(root, &["add", ".gitignore", "README.md", "apps/web/app.ts"]);
    git(root, &["commit", "-m", "initial"]);

    init_project(root).expect("init");
    dir
}

#[test]
fn parallel_worktrees_isolate_files_monorepo_envs_and_sqlite_dbs() {
    let dir = setup_worktree_repo();
    let root = dir.path();

    let custom_dir = TempDir::new().expect("custom parent");
    let beta_path = custom_dir.path().join("custom-beta");

    // Create two worktrees simultaneously: one default path, one explicit --path.
    let wt_a = create_worktree(root, "agent-alpha", None).expect("create alpha");
    let wt_b = create_worktree(root, "agent-beta", Some(&beta_path)).expect("create beta");

    assert_eq!(wt_a.branch, "worktree/agent_alpha");
    assert_eq!(wt_b.branch, "worktree/agent_beta");

    let path_a = Path::new(&wt_a.path);
    let path_b = Path::new(&wt_b.path);
    assert!(path_a.is_dir());
    assert!(path_b.is_dir());

    // Monorepo .env* files were copied into matching relative paths in both worktrees.
    assert_eq!(
        fs::read_to_string(path_a.join(".env")).unwrap(),
        fs::read_to_string(root.join(".env")).unwrap()
    );
    assert_eq!(
        fs::read_to_string(path_b.join("apps/web/.env.local")).unwrap(),
        fs::read_to_string(root.join("apps/web/.env.local")).unwrap()
    );

    // Mutate files and SQLite rows differently in wt_a and wt_b.
    fs::write(path_a.join("README.md"), "# alpha\n").expect("write alpha readme");
    fs::write(path_b.join("README.md"), "# beta\n").expect("write beta readme");

    {
        let conn_a = Connection::open(path_a.join("prisma/dev.db")).expect("open alpha db");
        conn_a
            .execute("INSERT INTO items VALUES (10, 'only-alpha')", [])
            .expect("insert alpha");
    }
    {
        let conn_b = Connection::open(path_b.join("prisma/dev.db")).expect("open beta db");
        conn_b
            .execute("DELETE FROM items WHERE id = 2", [])
            .expect("delete beta");
        conn_b
            .execute("INSERT INTO items VALUES (20, 'only-beta')", [])
            .expect("insert beta");
    }

    // Main repo files and DB must have zero cross-contamination.
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "# main\n"
    );
    {
        let main_conn = Connection::open(root.join("prisma/dev.db")).expect("open main db");
        let labels: Vec<String> = main_conn
            .prepare("SELECT label FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(labels, vec!["seed-1", "seed-2"]);
    }
    {
        let conn_a = Connection::open(path_a.join("prisma/dev.db")).expect("reopen alpha db");
        let labels: Vec<String> = conn_a
            .prepare("SELECT label FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(labels, vec!["seed-1", "seed-2", "only-alpha"]);
    }
    {
        let conn_b = Connection::open(path_b.join("prisma/dev.db")).expect("reopen beta db");
        let labels: Vec<String> = conn_b
            .prepare("SELECT label FROM items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(labels, vec!["seed-1", "only-beta"]);
    }

    // Verify `unwipe branch list` CLI output includes both worktrees.
    let list_out = Command::new(env!("CARGO_BIN_EXE_unwipe"))
        .args(["branch", "list"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("branch list");
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_stdout.contains("agent_alpha"));
    assert!(list_stdout.contains("agent_beta"));

    // Remove alpha by name and beta by canonicalized path.
    remove_worktree(root, "agent-alpha").expect("remove alpha by name");
    assert!(!path_a.exists());

    let rm_out = Command::new(env!("CARGO_BIN_EXE_unwipe"))
        .args(["branch", "remove", &wt_b.path])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("remove beta by path");
    assert!(
        rm_out.status.success(),
        "branch remove by path failed: {}",
        String::from_utf8_lossy(&rm_out.stderr)
    );
    assert!(!path_b.exists());
    assert!(list_worktrees(root).expect("list after rm").is_empty());
}

#[test]
fn rejects_unsafe_names_duplicates_and_rolls_back_on_failure() {
    let dir = setup_worktree_repo();
    let root = dir.path();

    for bad in ["-flag", "--orphan", "../escape", "sub/branch"] {
        assert!(
            create_worktree(root, bad, None).is_err(),
            "unsafe worktree name '{bad}' must be rejected"
        );
    }

    // Duplicate branch / slug rejection
    let ok = create_worktree(root, "feat-1", None).expect("create feat-1");
    assert!(create_worktree(root, "feat_1", None).is_err());
    remove_worktree(root, &ok.slug).expect("cleanup feat-1");

    // Failure during setup AFTER git_worktree_add (unreachable localhost Postgres) rolls back worktree & index.
    let uw = root.join(".unwipe");
    fs::write(
        root.join(".env"),
        "DATABASE_URL=\"postgres://postgres:pw@127.0.0.1:59999/app_dev\"\n",
    )
    .expect("write unreachable pg env");
    let mut cfg = Config::load(&uw).expect("load cfg");
    cfg.databases.push(DatabaseConfig::Postgres {
        name: "unreachable_pg".to_string(),
        url_envs: vec!["DATABASE_URL".to_string()],
        env_file: Some(".env".to_string()),
        mode: "template_db".to_string(),
        allow_remote: false,
    });
    cfg.save(&uw).expect("save cfg");

    assert!(create_worktree(root, "broken-wt", None).is_err());
    assert!(
        !uw.join("worktrees/broken_wt").exists(),
        "partial worktree directory must be removed on failure"
    );
    assert!(list_worktrees(root).expect("list").is_empty());
    let wt_list = git(root, &["worktree", "list"]);
    assert!(
        !wt_list.contains("broken_wt"),
        "git worktree must be rolled back: {wt_list}"
    );
    let branches = git(root, &["branch", "--list", "worktree/*"]);
    assert!(
        branches.is_empty(),
        "temporary worktree branch must be deleted on rollback: {branches}"
    );
}

#[test]
fn teardown_when_worktree_dir_already_deleted_on_disk() {
    let dir = setup_worktree_repo();
    let root = dir.path();

    // Pass a non-canonical parent path (e.g. /var/folders/... on macOS) so canonicalize_best_effort
    // is exercised after the directory itself is removed.
    let explicit_dir = TempDir::new().expect("explicit parent");
    let non_canon_wt = explicit_dir.path().join("deleted-wt");
    let wt = create_worktree(root, "gone-wt", Some(&non_canon_wt)).expect("create gone-wt");
    assert!(Path::new(&wt.path).is_dir());

    fs::remove_dir_all(&non_canon_wt).expect("manually delete worktree dir");
    assert!(!non_canon_wt.exists());

    let removed = remove_worktree(root, &non_canon_wt.to_string_lossy())
        .expect("remove_worktree must resolve deleted worktree by path");
    assert_eq!(removed.slug, "gone_wt");
    assert!(list_worktrees(root).expect("list").is_empty());

    let wt_list = git(root, &["worktree", "list"]);
    assert!(
        !wt_list.contains("gone_wt"),
        "git worktree prune should clean stale entry: {wt_list}"
    );
}

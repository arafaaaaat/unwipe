# PLAN.md — unwipe (Local Full-Stack Time Machine & DB Brancher)

## 1. Mission & Non-Negotiable Constraints
Build `unwipe`, a single-binary, local-first Rust CLI that provides:
1. **Sub-second atomic snapshots and rollbacks** across workspace files (including untracked and gitignored `.env*` files across monorepos) AND local databases (SQLite + PostgreSQL).
2. **Instant database branching for `git worktree`** so parallel coding agents never collide on the same local database.
3. **Zero-config agent harness hooks** (Claude Code, Gemini CLI, Codex CLI) that auto-snapshot before destructive shell commands and auto-clone databases when worktrees spawn.

### Hard Engineering Rules
- **Single static binary, zero background daemon, zero cloud/S3/MinIO dependencies.**
- **Localhost-only database safety rail (CRITICAL):** Refuse any PostgreSQL connection string whose host is not explicitly local (`localhost`, `127.0.0.1`, `::1`, or a Unix domain socket path) unless the user explicitly sets `allow_remote = true` in `.unwipe/config.toml`. Never risk dropping a staging or production database copied into `.env`.
- **Never corrupt a live database:**
  - SQLite MUST use `rusqlite::backup::Backup` opened with `SQLITE_OPEN_READ_WRITE` + `busy_timeout(5000ms)` (falling back to `SQLITE_OPEN_READ_ONLY` only on OS permission errors).
  - PostgreSQL v0.1 uses **only** `template_db` (`CREATE DATABASE ... WITH TEMPLATE ...`) with async session-termination polling. Do NOT build `docker_cow` in v0.1 (deferred to v0.2 due to macOS VM named volumes and Linux `0700` UID permission barriers).
- **Every `undo` must be reversible:** Automatically capture a `pre-undo` safety snapshot before restoring (skippable via `--no-safety-snap`).
- **Concurrency safety:** Every mutating command (`init`, `snap`, `undo`, `prune`, `branch create/remove`) MUST acquire an exclusive OS advisory lock on `.unwipe/.lock` via `std::fs::File::lock()` (native in Rust 1.89+).
- **Never pollute `git log` or `.git/refs/heads`:** All snapshot metadata and blobs live strictly under `.unwipe/` (idempotently added to `.git/info/exclude`). Record `git_head` SHA + branch in manifests to warn on `HEAD` drift during `undo`.
- **Strict stdout hygiene (including child processes):** Never inherit `stdout` on any spawned child process (`git`, etc.)—always set `.stdout(Stdio::piped())` or `.stdout(Stdio::null())`. Hook subcommands MUST strictly obey each harness's stdout protocol.
- **Speed budget:** Warm file + SQLite snapshot/restore under 100ms; local Postgres snapshot/restore under 500ms on a 100MB dev database.
- **No scope creep in v0.1:** Do NOT build `docker_cow`, a web UI, cloud sync, MySQL/MongoDB adapters, or LLM-powered summaries.

---

## 2. Tech Stack & Dependencies
- **Language:** Rust (Edition 2024, MSRV 1.89+ for native `std::fs::File::lock()`)
- **Core Crates:**
  - `clap` (derive) — CLI parsing
  - `tokio` (rt-multi-thread, macros, process, fs, time) — async DB orchestration & polling
  - `reflink-copy` (`0.1.34`) — cross-platform OS CoW reflinks (APFS, Btrfs/XFS, ReFS) with copy fallback
  - `rusqlite` (features = `["bundled", "backup"]`) — WAL-safe SQLite online backup API
  - `tokio-postgres` — PostgreSQL connections, session termination, template DB cloning, schema/stat introspection
  - `url` — safe connection-string parsing, localhost validation, ORM query-param stripping, and DB-name rewriting
  - `blake3` — content-addressed hashing for workspace file blobs and snapshot ID suffixes
  - `ignore` — fast directory walking respecting `.gitignore` while explicitly whitelisting monorepo `.env*` files
  - `serde`, `serde_json`, `toml` — manifests, stat cache, config, and hook JSON stdin/stdout
  - `chrono` — UTC timestamps for sortable snapshot IDs
  - `regex` — risky command matcher for agent hooks
  - `anyhow`, `thiserror` — error handling
  - `tempfile` (dev-dependency) — isolated integration tests

---

## 3. Repository Layout
```text
unwipe/
├── Cargo.toml
├── PLAN.md
├── AGENTS.md
├── src/
│   ├── main.rs                # Entrypoint & command dispatch
│   ├── cli.rs                 # Clap CLI structs
│   ├── config.rs              # .unwipe/config.toml auto-detection & persistence
│   ├── git.rs                 # Read-only HEAD/branch lookup, .git/info/exclude, piped git worktree wrapper
│   ├── manifest.rs            # Snapshot metadata schema, sortable IDs, prefix lookup, & timeline index
│   ├── storage/
│   │   ├── mod.rs
│   │   ├── lock.rs            # RAII exclusive advisory lock on .unwipe/.lock (std::fs::File::lock)
│   │   ├── cow.rs             # reflink-copy wrapper + atomic temp-file-and-rename helpers
│   │   ├── stat_cache.rs      # .unwipe/stat_cache.json (path -> size, mtime_ns, blake3)
│   │   └── blobs.rs           # BLAKE3 content-addressed file store (.unwipe/blobs/)
│   ├── drivers/
│   │   ├── mod.rs             # SnapshotDriver trait (detect, snap, restore, branch, drop_branch, diff)
│   │   ├── files.rs           # Tracked + untracked + monorepo .env* driver with path-traversal/symlink guards
│   │   ├── sqlite.rs          # WAL-safe SQLite driver (READ_WRITE backup + WAL/SHM cleanup)
│   │   ├── pg_url.rs          # URL parser, localhost guard, ORM query-param stripper, & .env rewriter
│   │   └── postgres.rs        # Postgres template_db engine with async termination polling
│   ├── worktree.rs            # git worktree + DB clone + monorepo .env* DATABASE_URL/DIRECT_URL rewriter
│   └── hooks/
│       ├── mod.rs             # Risky command classifier, absolute exe resolver, & hook dispatcher
│       ├── claude.rs          # .claude/settings.local.json (default) / .claude/settings.json (--shared)
│       ├── gemini.rs          # .gemini/settings.json (BeforeTool, strict {} stdout, GEMINI_PROJECT_DIR)
│       └── codex.rs           # .codex/hooks.json (PreToolUse, non-empty stderr on exit 2)
├── tests/
│   ├── files_and_safety.rs    # E2E: tracked/untracked/nested .env, pre-undo reversibility, HEAD drift, lock, stat cache
│   ├── files_and_sqlite.rs    # E2E: live WAL connection + DROP TABLE on SQLite -> unwipe undo + diff
│   ├── postgres_e2e.rs        # E2E (env gated): DROP TABLE on Postgres -> unwipe undo + prune
│   ├── worktree_branch.rs     # E2E: isolated DB per worktree + monorepo .env* patch + teardown
│   └── hooks_contract.rs      # E2E: pipe JSON fixtures into hook subcommands, assert exact stdout/stderr/exit codes
└── benches/
    └── pg_dump_vs_unwipe.sh   # Reproducible 50k-row benchmark script for README
```

---

## 4. Storage Layout & Data Contracts

### `.unwipe/` Directory Layout (Project-Local)
```text
.unwipe/
├── .lock                      # Exclusive OS advisory lock file for concurrent agents
├── config.toml                # Detected resources, ignore rules, DB safety flags, hook patterns
├── index.json                 # Ordered snapshot IDs, HEAD pointer, & active worktree map
├── stat_cache.json            # File stat cache: rel_path -> { size, mtime_ns, blake3 }
├── blobs/                     # BLAKE3 content-addressed workspace file blobs
├── worktrees/                 # Managed git worktrees (default root)
└── snapshots/
    └── <snap_id>/             # Format: YYYYMMDDTHHMMSSZ_<4-hex> (e.g. 20261212T123045Z_a3f9)
        ├── manifest.json      # Files tree, git_head/branch, DB stats, trigger/safety metadata
        └── sqlite/            # Backed-up .db files
```

### Snapshot ID Format & Resolution
- Format: UTC timestamp + 4 lowercase hex chars derived from `blake3(nanos || pid || seq)`: `20261212T123045Z_a3f9`.
- Commands accepting `[SNAP_ID]` (`undo`, `diff`) MUST resolve exact IDs, unique prefixes, or unique 4-hex suffixes (e.g., `unwipe undo a3f9`), returning a clear disambiguation error if multiple snapshots match.

### `config.toml` Schema
```toml
version = 1

[files]
include_ignored = [".env", ".env.local", ".env.development", ".env.test"] # Matched by filename anywhere in repo (excluding ignored build dirs)
exclude = [".git", ".unwipe", "node_modules", "target", ".next", "dist", "build", "venv", ".venv", "__pycache__"]
max_file_size_mb = 50

[[databases]]
name = "main_sqlite"
kind = "sqlite"
path = "./prisma/dev.db"

[[databases]]
name = "main_pg"
kind = "postgres"
url_envs = ["DATABASE_URL", "DIRECT_URL"]  # Read from .env* or process env; never store raw passwords in config.toml
env_file = ".env"                          # Relative path to primary .env where URL was discovered
mode = "template_db"                       # Sole v0.1 mode
allow_remote = false                       # CRITICAL: blocks non-localhost hosts unless explicitly set true
```

### CLI Surface (v0.1 Exact Commands)
```text
unwipe init                                             Auto-detect .git, monorepo .env*, SQLite files, & local Postgres
unwipe snap [MESSAGE]                                   Create atomic snapshot of files + all configured DBs
unwipe list                                             Show timeline (ID, timestamp, git branch, message, files, DB summary)
unwipe undo [SNAP_ID] [--no-safety-snap]                Save pre-undo safety snapshot, then restore files + DBs
unwipe diff [SNAP_ID]                                   Show changed files + DB table/row-count deltas
unwipe prune [--keep N]                                 Garbage-collect old snapshots, unreferenced blobs, & template DBs
unwipe branch create <NAME> [--path <DIR>]              Create git worktree + isolated DB clone + patched .env*
unwipe branch remove <NAME>                             Drop cloned DB(s) + remove git worktree
unwipe branch list                                      List active unwipe worktrees and their cloned DBs
unwipe hook install [claude|gemini|codex|all] [--shared] [--strict]
                                                        Install harness hooks safely (absolute exe path, JSON merge)
unwipe hook run <claude|gemini|codex> [--strict]        Internal command invoked by agent harnesses
unwipe hook worktree-create                             Claude Code WorktreeCreate handler
unwipe hook worktree-remove                             Claude Code WorktreeRemove handler
```

---

## 5. Core Engine Technical Specs

### A. Workspace Files Driver (`src/drivers/files.rs`)
- Walk project root via `ignore::WalkBuilder`, skipping `config.files.exclude` and `.unwipe/`.
- Explicitly include files matching `config.files.include_ignored` basenames anywhere in non-excluded subdirectories (supports monorepos like `apps/web/.env`, `packages/db/.env`).
- **Symlinks & path safety:**
  - Always use `symlink_metadata` (never follow symlinks during walk or restore).
  - Record symlink targets verbatim without reading external targets.
  - Validate every manifest relative path before touching disk on restore: reject any path containing `..`, root/prefix components, or resolving outside the canonicalized project root.
- **Stat cache & large-file guard:**
  - Check `.unwipe/stat_cache.json`; if `(size, mtime_ns)` matches and the blob exists in `.unwipe/blobs/`, reuse the cached BLAKE3 hash without re-reading the file.
  - Skip files larger than `max_file_size_mb` (default 50 MB), logging a concise warning to `stderr` and recording them in `manifest.json` under `skipped_large_files` so restore never deletes them.
- **Atomic blob writes:** Write new blobs to `.unwipe/blobs/.tmp_<pid>_<seq>`, then atomically rename to `.unwipe/blobs/<blake3>`.
- **Restore & Git HEAD drift check:**
  - Compare current `git HEAD` against `manifest.git_head`; if `HEAD` moved, print a clear warning to `stderr` (never mutate `.git/`).
  - Delete files created since snapshot (except excluded paths and `skipped_large_files`), restore modified/deleted files from blobs via `reflink_copy::reflink_or_copy` (temp file + atomic rename), and restore POSIX executable/mode bits.

### B. SQLite Driver (`src/drivers/sqlite.rs`)
- **Snap:**
  - Open source DB with `SQLITE_OPEN_READ_WRITE` + `busy_timeout(Duration::from_millis(5000))` so WAL `-shm` mapping never fails with `SQLITE_READONLY` (fall back to `SQLITE_OPEN_READ_ONLY` only if filesystem permissions forbid writing).
  - Run `rusqlite::backup::Backup::new(&src, &dst)` into `.unwipe/snapshots/<id>/sqlite/<name>.db`.
- **Restore:**
  - Remove stale `-wal` and `-shm` sidecar files alongside target `.db`.
  - Restore snapshot `.db` via atomic sibling temp copy (`reflink_or_copy`) + rename.
  - On Windows sharing errors (`ERROR_SHARING_VIOLATION`), retry up to 5 times (50ms backoff) and return an actionable error naming the locked `.db` file. On Unix, if `-wal` or `-shm` existed prior to restore, emit a brief `stderr` note reminding the user to restart any running dev server holding an open file descriptor to the old inode.
- **Introspection:**
  - Query `sqlite_master` (`type = 'table' AND name NOT LIKE 'sqlite_%'`).
  - Record table names and row counts (`COUNT(*)` is fast on local dev SQLite; cap/timeout gracefully if huge).

### C. PostgreSQL Driver (`src/drivers/postgres.rs` & `src/drivers/pg_url.rs`)
- **URL Parsing & Localhost Guard (`pg_url.rs`):**
  - Parse `DATABASE_URL` (and optional `DIRECT_URL`) strictly using `url::Url` (never regex).
  - **Localhost allowlist:** Verify host is `localhost`, `127.0.0.1`, `::1`, or a Unix socket (`host=/...`). If not, **abort immediately** with a clear safety error unless `allow_remote = true` in `config.toml`.
  - **ORM query-param stripping:** Before handing a connection config to `tokio-postgres`, strip non-libpq query parameters commonly added by Prisma/Drizzle/Supabase (`schema`, `pgbouncer`, `connection_limit`, `pool_timeout`, `statement_cache_size`, `directUrl`, etc.). Preserve ALL original query parameters intact when rewriting `.env*` files for worktrees.
  - **Identifier safety:** Validate and double-quote all generated DB names (`"unwipe_<short_id>"`, `"<db>_wt_<slug>"`) matching `^[a-zA-Z0-9_]+$` and strictly truncated/hashed to fit PostgreSQL's 63-byte identifier limit.
- **Async Session Termination Polling:**
  - Helper `terminate_and_wait(client, db_name, timeout = 2000ms)`:
    1. Execute `SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid();`.
    2. Poll `SELECT count(*) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid();` every 25ms until `0` (re-issuing terminate if a pooler reconnects), failing cleanly after timeout with active application names from `pg_stat_activity`.
- **Operations (`template_db` engine):**
  - Detect server major version (`SHOW server_version_num;`): use `STRATEGY FILE_COPY` on PG 15+ (version >= 150000), omit `STRATEGY FILE_COPY` on PG below 15.
  - **Snap:** Connect to maintenance DB (`postgres`), run `terminate_and_wait`, then `CREATE DATABASE "unwipe_<short_id>" WITH TEMPLATE "<target_db>" [STRATEGY FILE_COPY];`.
  - **Restore:** Run `terminate_and_wait` on `<target_db>`, `DROP DATABASE IF EXISTS "<target_db>";`, then `CREATE DATABASE "<target_db>" WITH TEMPLATE "unwipe_<short_id>" [STRATEGY FILE_COPY];`.
  - **Branch:** Run `terminate_and_wait` on `<target_db>`, then `CREATE DATABASE "<target_db>_wt_<slug>" WITH TEMPLATE "<target_db>" [STRATEGY FILE_COPY];`.
  - **Prune / Drop Branch:** `terminate_and_wait`, then `DROP DATABASE IF EXISTS "<name>";`.
- **Fast Introspection:**
  - **During `snap` (fast path under 5ms):** Query `pg_stat_user_tables` (`schemaname`, `relname`, `n_live_tup`)—zero sequential table scans.
  - **During `diff`:** Compare table lists and `n_live_tup` (optionally running exact `COUNT(*)` only for tables whose estimated `n_live_tup` is below 100,000 rows).
- **Documented Trade-off:** Because `template_db` terminates active dev connections to the target DB, hooks MUST only trigger on genuinely destructive/mutating commands—never on read-only commands.

### D. Worktree + DB Branching (`src/worktree.rs`)
- `unwipe branch create <name> [--path <dir>]`:
  1. Sanitize `<name>` into a valid git branch & SQL identifier slug (`^[a-z0-9_]+$`, max length preserving PG 63-byte DB name limit).
  2. Resolve target directory (explicit `--path` or `.unwipe/worktrees/<slug>`).
  3. Spawn `git worktree add -b worktree/<slug> <dir>` with `.stdout(Stdio::piped())` and `.stderr(Stdio::piped())` (never inherit `stdout`).
  4. Copy all discovered `.env*` files from main repo into matching relative paths in the new worktree.
  5. For each SQLite DB: clone `.db` via `rusqlite::backup::Backup` into the corresponding path inside the worktree.
  6. For each Postgres DB: create isolated DB `<orig_db>_wt_<slug>` and rewrite `DATABASE_URL` and `DIRECT_URL` (all configured `url_envs`) inside the worktree's `.env*` files—updating ONLY the database path segment via `url::Url` while preserving comments, blank lines, quotes, credentials, host, port, and query params (`?schema=public`).
  7. Register worktree + cloned DB list in `.unwipe/index.json` atomically.
- `unwipe branch remove <name_or_path>`:
  1. Look up entry by name or canonicalized worktree path in `.unwipe/index.json`.
  2. Drop all associated cloned Postgres databases (`terminate_and_wait` + `DROP DATABASE IF EXISTS`).
  3. Run `git worktree remove --force <path>` with piped `stdout`/`stderr`.
  4. Remove entry from `.unwipe/index.json` atomically.

---

## 6. Agent Harness Hook Integrations (`src/hooks/`)

### Shared Hook Rules
- **Absolute binary path:** When `unwipe hook install` writes hook commands, resolve `std::env::current_exe()` so hooks work even when a harness runs with a sanitized `PATH` (where `~/.cargo/bin` is missing).
- **Risky command detector:** Parse stdin JSON, extract the shell command, and trigger `unwipe snap "auto: <truncated cmd>"` ONLY if it matches state-mutating/destructive patterns:
  - Migrations / ORMs: `prisma\s+(migrate|db\s+push|db\s+seed)`, `drizzle-kit`, `alembic`, `rails\s+db:`, `typeorm`, `knex`, `sequelize`, `sqlx\s+migrate`, `atlas\s+migrate`, `supabase\s+db`
  - Raw DB CLIs: `\b(psql|sqlite3|pg_restore|dropdb)\b`
  - Destructive SQL or FS ops: `(?i)\b(DROP\s+TABLE|DROP\s+DATABASE|TRUNCATE|DELETE\s+FROM)\b`, `rm\s+-[a-zA-Z]*[rf]`, `git\s+(reset\s+--hard|clean\s+-fd)`
- **Pre-tool error behavior:** Fail-open by default (log warning to `stderr` and exit `0` so we never brick a developer's workflow), unless `--strict` is enabled (exit `2` + non-empty `stderr` reason).

### Harness-Specific Contracts (Verified Dec 2026)
1. **Claude Code (`src/hooks/claude.rs`):**
   - **Target file:** Default to **`.claude/settings.local.json`** (machine-local, gitignored) so teammates without `unwipe` are unaffected. Support `--shared` to write to `.claude/settings.json`. Merge JSON safely without clobbering existing user hooks.
   - **`PreToolUse` (`"matcher": "Bash"`):** Runs `<abs_exe> hook run claude`. Exit `0` with **empty `stdout`**; diagnostics to `stderr`. With `--strict`, exit `2` + non-empty `stderr`.
   - **`WorktreeCreate`:** Runs `<abs_exe> hook worktree-create`. Reads stdin JSON `{ "name": "...", "cwd": "..." }`, executes `branch create`, sends all logs strictly to `stderr`, and prints **ONLY** the single absolute worktree path to `stdout`. **MUST fail-closed:** on any error, print error to `stderr`, emit nothing to `stdout`, and exit non-zero (never exit `0` with empty `stdout`, which hangs Claude).
   - **`WorktreeRemove`:** Runs `<abs_exe> hook worktree-remove`. Reads stdin JSON `{ "worktree_path": "..." }`, drops cloned DB(s), and removes worktree.
2. **Gemini CLI (`src/hooks/gemini.rs`):**
   - **Target file:** `.gemini/settings.json`. Merge `BeforeTool` (`"matcher": "run_shell_command"`) -> `<abs_exe> hook run gemini`.
   - **Project root resolution:** Check `GEMINI_PROJECT_DIR`, then `GEMINI_CWD`, then `std::env::current_dir()`.
   - **Strict stdout rule:** ALWAYS emit **only** `{}` (valid JSON) to `stdout`—even on fail-open errors—so Gemini never falls back to treating plain text as a `systemMessage`. Route all logs to `stderr`.
   - Print a brief install note reminding the user Gemini fingerprints project hooks and will prompt to trust on first run.
3. **Codex CLI (`src/hooks/codex.rs`):**
   - **Target file:** `.codex/hooks.json`. Merge `PreToolUse` (`"matcher": "Bash"`) -> `<abs_exe> hook run codex`.
   - **Strict `exit 2` rule:** Whenever `--strict` blocks a tool call with exit code `2`, ALWAYS write a non-empty explanation to `stderr` (Codex treats exit `2` with empty `stderr` as a broken hook).
   - Print a post-install hint reminding the user to run `/hooks` in Codex CLI to review and trust the hook hash (and re-trust if the binary path changes).

---

## 7. Phased Build Roadmap (Execute One Phase at a Time)

Do NOT advance to the next phase until all tests in the current phase pass (`cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`). Commit cleanly after each phase.

### Phase 0 — Project Scaffold & Harness Setup
- **Deliverables:** Initialize Cargo project (`name = "unwipe"`, `edition = "2024"`, `rust-version = "1.89"`), add dependencies in `Cargo.toml`, create stub modules matching Section 3, add `.gitignore`.
- **Gate:** `cargo check` and `cargo test` succeed; `unwipe --help` prints all subcommands and flags.

### Phase 1 — Locking, Stat Cache, Config Auto-Detection & Reversible File Engine
- **Deliverables:**
  - `src/storage/lock.rs` (`File::lock()` RAII guard), `src/storage/cow.rs`, `src/storage/stat_cache.rs`, `src/storage/blobs.rs`.
  - `src/git.rs` (`HEAD` SHA/branch lookup, `.git/info/exclude` updater).
  - `src/config.rs`: `unwipe init` detects `.git`, monorepo `.env*` files, `*.db`/`*.sqlite*`, and `DATABASE_URL`/`DIRECT_URL`.
  - `src/manifest.rs`: sortable `YYYYMMDDTHHMMSSZ_<4-hex>` IDs + prefix/suffix resolver.
  - `src/drivers/files.rs`: `snap`, `list`, `undo` (with automatic `pre-undo` safety snapshot + `HEAD` drift warning), `diff`, `prune`, symlink/path-traversal guards, and `max_file_size_mb` skip guard.
- **Gate (`tests/files_and_safety.rs`):** Integration tests prove:
  1. Byte-for-byte restoration of tracked files, untracked files, and nested monorepo `.env` files, with warm snap/restore under 100ms.
  2. `unwipe undo` creates a `pre-undo` safety snapshot so running `unwipe undo <pre-undo-id>` restores the undone state.
  3. Moving `git HEAD` between `snap` and `undo` triggers a `stderr` drift warning without touching `.git/`.
  4. Files exceeding `max_file_size_mb` are skipped on `snap` and preserved on `undo`; path-traversal manifest entries are rejected.
  5. Concurrent lock acquisition serializes cleanly via `.unwipe/.lock`.

### Phase 2 — WAL-Safe SQLite Engine
- **Deliverables:** `src/drivers/sqlite.rs` using `SQLITE_OPEN_READ_WRITE` + `busy_timeout(5000ms)` with `rusqlite::backup::Backup`, WAL/SHM cleanup + atomic rename on restore, open-FD notice/retry handling, and table/row-count diffing.
- **Gate (`tests/files_and_sqlite.rs`):** Opens a SQLite DB in `WAL` mode with an active open connection, inserts 10,000 rows, runs `unwipe snap`, runs `DROP TABLE users;` and deletes `.env`, verifies `unwipe diff` reports the exact dropped table + row delta, runs `unwipe undo`, and verifies all 10,000 rows + `.env` are restored.

### Phase 3 — Hardened PostgreSQL Engine (`template_db`)
- **Deliverables:** `src/drivers/pg_url.rs` and `src/drivers/postgres.rs` implementing localhost allowlist guard, ORM query-param stripping, identifier sanitization (63-byte cap), async `pg_terminate_backend` + `pg_stat_activity` polling loop, PG 15+ `STRATEGY FILE_COPY` with PG below 15 fallback, fast `pg_stat_user_tables` snap stats, exact `diff` counts, and `prune` cleanup.
- **Gate:**
  - Unit tests verify: remote URLs (`neon.tech`, `rds.amazonaws.com`, `supabase.co`) are rejected unless `allow_remote = true`; Prisma query params (`?schema=public&pgbouncer=true`) strip cleanly for `tokio-postgres` and stay intact on `.env` rewrite; long DB names truncate/hash cleanly within 63 bytes.
  - E2E test (`tests/postgres_e2e.rs`, gated on `UNWIPE_TEST_PG_URL`) proves `DROP TABLE` + schema recovery under 500ms while another idle connection is open, plus `unwipe prune` dropping template DBs.

### Phase 4 — Parallel Agent Worktree & DB Branching
- **Deliverables:** `src/worktree.rs` implementing `unwipe branch create`, `remove`, and `list`, including monorepo `.env*` copying, line/comment/quote-preserving `DATABASE_URL`/`DIRECT_URL` rewriting, SQLite cloning, and piped-stdio `git worktree` execution.
- **Gate (`tests/worktree_branch.rs`):** Creates two worktrees simultaneously, mutates files + DB rows differently in each worktree, asserts `.env` comments/query params remain intact and zero cross-contamination occurs with the main repo DB, and verifies clean teardown via `branch remove`.

### Phase 5 — Hardened 2026 Cross-Harness Hook Integrations
- **Deliverables:** `src/hooks/` implementing absolute `current_exe()` path resolution, safe JSON merging, `.claude/settings.local.json` default (`--shared` opt-in), `WorktreeCreate` fail-closed contract, Gemini `{}` JSON-only stdout + `GEMINI_PROJECT_DIR` support, and Codex non-empty `stderr` on `--strict` exit `2`.
- **Gate (`tests/hooks_contract.rs`):** Pipes exact JSON fixtures for Claude Code, Gemini CLI, and Codex CLI into the compiled binary and verifies:
  1. Safe commands (`ls`, `git status`) skip snapshotting and exit `0` in under 25ms.
  2. Risky commands (`npx prisma migrate reset --force`) trigger a snapshot.
  3. Gemini hook prints strictly `{}` to `stdout` on both normal runs and simulated fail-open errors.
  4. Claude `WorktreeCreate` prints strictly one absolute path to `stdout` (zero leaked `git` output) on success, and exits non-zero with empty `stdout` on failure.
  5. Codex `--strict` failure exits `2` with non-empty `stderr`.
  6. `hook install` writes absolute binary paths and merges without clobbering pre-existing hooks.

### Phase 6 — Polish, Benchmarks & Viral Demo Kit
- **Deliverables:**
  - `benches/pg_dump_vs_unwipe.sh`: seeds a 50k-row Postgres DB, benchmarks `pg_dump`/`pg_restore` vs `unwipe snap`/`unwipe undo`, outputs Markdown table.
  - Crisp CLI output with elapsed milliseconds (`Restored 42 files + postgres(main_pg: ~50,000 rows) in 184ms`).
  - `README.md` structured around the 15-second demo GIF slot, 1-line install, localhost safety guarantee, benchmark table, and `WorktreeCreate` parallel-agent workflow.
  - GitHub Actions CI (`.github/workflows/ci.yml`) testing Linux + macOS + Windows compile check + `clippy` + `fmt`.
- **Gate:** Full `cargo test --workspace`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, and release build pass cleanly.

---

## 8. Deferred to v0.2 (Do Not Build Now)
- Opt-in `docker_cow` backend for multi-gigabyte bind-mounted local Postgres volumes.
- MySQL / Redis / MongoDB drivers.
- Interactive TUI timeline browser.

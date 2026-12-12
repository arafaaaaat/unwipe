# unwipe

[![crates.io](https://img.shields.io/crates/v/unwipe.svg)](https://crates.io/crates/unwipe)
[![CI](https://github.com/arafaaaaat/unwipe/actions/workflows/ci.yml/badge.svg)](https://github.com/arafaaaaat/unwipe/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/arafaaaaat/unwipe/blob/main/LICENSE)

![unwipe terminal demo](https://raw.githubusercontent.com/arafaaaaat/unwipe/main/assets/demo.gif)

**Sub-second atomic undo for local files, SQLite, and PostgreSQL — plus isolated DB branching for parallel `git worktrees` — built for AI coding agents.**

`unwipe` is a single Rust binary with zero daemon and zero cloud dependencies. When an agent runs `npx prisma migrate reset --force`, drops a table, wipes `.env` files, or spawns parallel `git worktrees`, `unwipe` snapshots and restores your entire local state—tracked files, untracked files, gitignored monorepo `.env*` files, WAL-mode SQLite databases, and local PostgreSQL databases—in tens of milliseconds without touching `git log` or `.git/refs`.

```console
$ unwipe snap "before auth refactor"
Snapshot 20261212T143012Z_a3f9 saved (102 files, 1 db) in 43 ms

# Agent wipes .env and drops a table
$ rm .env && sqlite3 app.db "DROP TABLE users;"

$ unwipe diff
Files:
  - .env (deleted)
Databases (app.db):
  - users (dropped, 10000 rows)

$ unwipe undo
Saved pre-undo safety snapshot 20261212T143045Z_9c1e
Restored 20261212T143012Z_a3f9 (102 files, 1 db) in 65 ms
```

---

## Quickstart

```bash
cargo install unwipe
```

```bash
# 1. Auto-detect .git, monorepo .env*, SQLite files, and local Postgres env vars
unwipe init

# 2. Take an atomic snapshot of files + all configured databases
unwipe snap "before auth refactor"

# 3. Inspect exact file + table/row-count changes after a bad migration or edit
unwipe diff

# 4. Save an automatic pre-undo safety snapshot, then roll everything back
unwipe undo
```

Every `unwipe undo` captures a `pre-undo` safety snapshot first (unless `--no-safety-snap` is passed), so you can undo an undo with `unwipe undo <pre-undo-id>` or `unwipe undo <4-hex-suffix>`.

---

## Measured Release Performance

Measured with [`benches/benchmark.sh`](https://github.com/arafaaaaat/unwipe/blob/main/benches/benchmark.sh) (`cargo build --release`) on **Apple M4 (macOS 27.2.1, Darwin arm64)** using APFS copy-on-write reflinks (`reflink-copy`) and Docker `postgres:17`:

| Workload | Operation | Time (ms) |
|---|---|---|
| 100 files + nested `.env*` + 10k-row WAL SQLite | `unwipe snap` (cold) | 66 ms |
| 100 files + nested `.env*` + 10k-row WAL SQLite | `unwipe snap` (warm stat cache) | 43 ms |
| 100 files + nested `.env*` + 10k-row WAL SQLite | `unwipe undo` (incl. `pre-undo` snap) | 65 ms |
| PostgreSQL 17 (50,000 rows) | `pg_dump` | 134 ms |
| PostgreSQL 17 (50,000 rows) | `psql < dump.sql` | 175 ms |
| PostgreSQL 17 (50,000 rows) | `unwipe snap` (`template_db`) | 97 ms |
| PostgreSQL 17 (50,000 rows) | `unwipe undo` (incl. `pre-undo` snap) | 124 ms |

Even at 50,000 rows, `unwipe` beats raw `pg_dump` / `psql` while handling session termination, workspace files, `.env*` files, and a reversible `pre-undo` safety snapshot in one atomic command.

*Methodology:* SQLite benchmarks used an active WAL-mode database (`10,000` rows) plus 100 TypeScript files and nested `.env` / `apps/web/.env.local` files; `unwipe undo` restored all deleted `.env*` files, modified source files, and a `DROP TABLE users` while taking a `pre-undo` snapshot. PostgreSQL benchmarks timed `pg_dump` / `psql` inside `postgres:17` vs. `unwipe snap` / `unwipe undo` over localhost TCP on a `50,000`-row table (`bench_users`).

---

## Parallel Agent Worktree & DB Branching

When multiple AI coding agents work in parallel `git worktrees`, sharing one local database causes schema collisions and corrupted test data. `unwipe branch` isolates every worktree with its own database clone and patched `.env*` files:

```bash
# Create a worktree at .unwipe/worktrees/agent_1 (or --path <DIR>)
# - Clones SQLite DB(s) via WAL-safe rusqlite::backup::Backup
# - Clones Postgres DB(s) as <orig_db>_wt_agent_1 via template_db
# - Copies all monorepo .env* files and rewrites DATABASE_URL / DIRECT_URL
#   while preserving comments, quotes, exports, and ?schema=public&pgbouncer=true
unwipe branch create agent-1

# List active unwipe worktrees and their isolated databases
unwipe branch list

# Drop cloned Postgres DB(s), remove the git worktree, and clean up index.json
unwipe branch remove agent-1
```

---

## AI Agent Hooks (Claude, Gemini, Codex)

Install pre-tool safety hooks and worktree lifecycle hooks using the resolved absolute `unwipe` binary path (safe under sanitized harness `PATH`s and merged idempotently without clobbering existing user hooks):

```bash
# Install for one or all harnesses
unwipe hook install claude      # Defaults to .claude/settings.local.json (--shared for .claude/settings.json)
unwipe hook install gemini      # Writes .gemini/settings.json (BeforeTool -> run_shell_command)
unwipe hook install codex       # Writes .codex/hooks.json (PreToolUse -> Bash)
unwipe hook install all

# Block risky commands (exit 2) if snapshotting fails instead of failing open
unwipe hook install all --strict
```

- **Fast-path overhead:** Safe commands (`ls`, `git status`, `cargo test`) skip snapshotting via a precompiled `RegexSet` and exit `0` in ~`8–10 ms`. Risky commands (`prisma migrate`/`db push`/`db seed`, `drizzle-kit`, `alembic`, `rails db:`, `typeorm`, `knex`, `sequelize`, `sqlx migrate`, `atlas migrate`, `supabase db`, `psql`, `sqlite3`, `pg_restore`, `dropdb`, `DROP TABLE`/`DROP DATABASE`/`TRUNCATE`/`DELETE FROM`, `rm -rf`, `git reset --hard`, `git clean -fd`) trigger an automatic snapshot before execution.
- **Claude Code:** Installs `PreToolUse`, `WorktreeCreate` (fail-closed single-line absolute path on `stdout`), and `WorktreeRemove`.
- **Gemini CLI:** Always emits strictly `{}` on `stdout` and resolves `GEMINI_PROJECT_DIR` / `GEMINI_CWD`; Gemini fingerprints project hooks and will prompt you to trust on first run.
- **Codex CLI:** Emits non-empty `stderr` on `--strict` exit `2`; run `/hooks` inside Codex CLI after installing or upgrading the binary to review and trust the hook hash.

---

## Security & Safety Guarantees

- **Localhost-only PostgreSQL guard:** Refuses any PostgreSQL host outside `localhost`, `127.0.0.1`, `::1`, or a local Unix domain socket (including `?host=` / `?hostaddr=` overrides) unless `allow_remote = true` is explicitly set in `.unwipe/config.toml`.
- **Zero credentials in `config.toml` or logs:** `.unwipe/config.toml` stores only env var names (`url_envs = ["DATABASE_URL", "DIRECT_URL"]`). URLs in logs, errors, and `Debug` output pass through `redact_url` (`***` / `[REDACTED]`).
- **Private storage & atomic writes:** `.unwipe/`, `.unwipe/blobs/`, and `.unwipe/snapshots/` are created with `0700` permissions on Unix. All metadata, blobs, and restored files use sibling temp files + `sync_all` + atomic `rename`.
- **No raw copies of live SQLite or Postgres:** SQLite snapshots use `rusqlite::backup::Backup` (`SQLITE_OPEN_READ_WRITE` + `5000ms` `busy_timeout`, `READ_ONLY` permission fallback) and clear stale `-wal`/`-shm` sidecars on restore. PostgreSQL uses `template_db` with `pg_terminate_backend` + `pg_stat_activity` polling.
- **Path-traversal & symlink defense:** Uses `symlink_metadata` everywhere, rejects `..` / root / prefix / symlinked ancestor escapes before touching disk on `undo`, masks restored Unix modes with `& 0o777`, and skips files exceeding `max_file_size_mb` (default `50 MB`) without deleting them on restore.
- **Memory & subprocess hardening:** `#![forbid(unsafe_code)]`, exclusive `.unwipe/.lock` advisory locking via `std::fs::File::try_lock`, `1 MiB` hook `stdin` cap, no shell (`sh -c`) spawns, and explicit `.stdout(Stdio::piped())` / `.stderr(Stdio::piped())` / `.stdin(Stdio::null())` on all child processes.

---

## v0.1 Scope

- PostgreSQL v0.1 supports `mode = "template_db"` only (using `STRATEGY FILE_COPY` on PostgreSQL 15+ and omitting it below 15). Because `template_db` terminates active dev connections to the target DB during snapshot/restore, hooks only trigger on mutating/destructive commands.
- Opt-in `docker_cow` for multi-gigabyte bind-mounted Postgres volumes, additional database drivers (MySQL/Redis/MongoDB), and an interactive TUI timeline are planned for v0.2.

---

## License

MIT — see [LICENSE](https://github.com/arafaaaaat/unwipe/blob/main/LICENSE).
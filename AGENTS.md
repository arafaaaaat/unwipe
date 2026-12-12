# AGENTS.md — Working Rules for `unwipe`

Read `PLAN.md` and `RULES.md` before writing code. Every security and systems invariant in `RULES.md` overrides convenience.

## Verification Commands
Run all three before completing any phase or commit:
```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```
When testing Postgres locally:
```bash
UNWIPE_TEST_PG_URL="postgres://postgres:postgres@localhost:5432/unwipe_test" cargo test --test postgres_e2e -- --nocapture
```

## Non-Negotiable Safety Invariants
1. **Localhost-only Postgres guard:** NEVER connect to, terminate sessions on, or drop a PostgreSQL database whose host is outside `localhost`, `127.0.0.1`, `::1`, or a Unix socket unless `allow_remote = true` is explicitly set in `.unwipe/config.toml`.
2. **No raw copies of live databases:**
   - SQLite MUST open with `SQLITE_OPEN_READ_WRITE` + `busy_timeout(5000ms)` (fallback `READ_ONLY` only on permission error), snapshot via `rusqlite::backup::Backup`, and remove `-wal`/`-shm` sidecars before atomic rename on restore.
   - Postgres v0.1 MUST use `template_db` only, with `pg_terminate_backend` followed by a `pg_stat_activity` polling loop until 0 other sessions remain.
   - Parse all Postgres URLs with `url::Url` (never regex); strip non-libpq ORM query params (`schema`, `pgbouncer`, `connection_limit`, etc.) before `tokio-postgres` connect, while preserving them when rewriting `.env*`.
3. **Reversible undo + exclusive locking:**
   - `unwipe undo` MUST take a `pre-undo` safety snapshot first unless `--no-safety-snap` is passed.
   - Every mutating command MUST hold an exclusive advisory lock on `.unwipe/.lock` via `std::fs::File::lock()` (Rust 1.89+).
4. **Never store secrets in `.unwipe/config.toml`:** Store only env var names (`url_envs = ["DATABASE_URL", "DIRECT_URL"]`), never raw credentials.
5. **Never write to `.git/` history or refs:** Only append `.unwipe/` to `.git/info/exclude` (idempotently). Record `git_head` in manifests and warn to `stderr` if `HEAD` drifted before `undo`.
6. **Atomic writes & path safety:** Write blobs, `manifest.json`, `index.json`, `stat_cache.json`, and restored DB files to a sibling temp file first, then atomically rename. Validate all manifest paths on restore (reject `..` and paths escaping project root); use `symlink_metadata` and never follow external symlinks.
7. **SQL identifier safety:** Validate and double-quote all generated Postgres DB names against `^[a-zA-Z0-9_]+$` and enforce the 63-byte PostgreSQL identifier limit.

## Stdout & Child-Process Hygiene (Strict)
1. **Never inherit `stdout` on child processes:** Every `std::process::Command` / `tokio::process::Command` (especially `git`) MUST explicitly set `.stdout(Stdio::piped())` or `.stdout(Stdio::null())`.
2. **Never use `println!` inside `src/hooks/`** except to emit the exact harness protocol payload:
   - `unwipe hook run claude`: **empty** `stdout`; diagnostics to `stderr`.
   - `unwipe hook run gemini`: **only** `{}` on `stdout` (including on fail-open errors); diagnostics to `stderr`.
   - `unwipe hook run codex`: **empty** `stdout`; diagnostics to `stderr`; `--strict` exit `2` MUST write a non-empty message to `stderr`.
   - `unwipe hook worktree-create`: **only** the single absolute path of the new worktree on `stdout`; diagnostics to `stderr`. **Fail-closed:** on error, emit empty `stdout` and exit non-zero.
3. **Hook install paths:** Always write the resolved absolute binary path (`std::env::current_exe()`) into hook configs. Default Claude Code installs to `.claude/settings.local.json` (`--shared` for `.claude/settings.json`).

## Code Style & Scope Discipline
- Rust Edition 2024, MSRV 1.89+.
- Keep URL parsing/rewriting, localhost validation, SQL identifier sanitization, JSON hook merging, and risky-command matching as small, pure, unit-tested functions.
- No `.unwrap()` or `.expect()` in `src/` production code (allowed in tests). Return `anyhow::Result` with `.context(...)`.
- Execute **one phase at a time** from `PLAN.md`. Do not build v0.2 features (`docker_cow`, TUI, extra DB engines).

## Ponytail Integration & Precedence
- **Strict priority order:** `RULES.md` > `PLAN.md` > Ponytail.
- Never drop or simplify a security invariant from `RULES.md` (localhost DB guard, `redact_url`, `0700` permissions, symlink checks, `File::lock`, `pre-undo` snapshots) or a planned module from `PLAN.md` in the name of YAGNI.
- Use Ponytail aggressively *inside* each module: prefer stdlib and plain functions over traits-with-one-impl, builder patterns, or extra crates.
- Mark deliberate v0.1 deferrals (such as `docker_cow` or multi-DB drivers) with `shortcut:` comments so `/ponytail-debt` tracks the v0.2 backlog automatically.
- At the end of each phase—after `cargo test`, `cargo clippy`, and `cargo fmt --check` pass—pause so I can run `/ponytail-review` before committing.

# RULES.md — Principal Systems & Security Engineering Standards (`unwipe`)

These are non-negotiable engineering and security standards. If a faster implementation violates a rule here, the rule wins.

---

## 1. Threat Model & Untrusted Inputs
Treat ALL of the following as untrusted input—never interpolate them blindly into SQL, paths, regexes, or CLI flags:
- Workspace filenames, symlink targets, and `.unwipe/` manifest entries (a cloned repo can contain malicious filenames or symlinks).
- Git branch names, worktree names, and `HEAD` refs (may contain `..`, leading `-`, spaces, null bytes, or SQL metacharacters).
- `.env*` file contents and `DATABASE_URL` / `DIRECT_URL` strings.
- Hook `stdin` JSON payloads from agent harnesses.
- Database table/schema names returned from SQLite or PostgreSQL catalogs.

---

## 2. Secret & Credential Hygiene
`unwipe` backs up `.env*` files and connects to databases—it is a high-value local secret boundary.
- **Directory permissions (Unix):** Create `.unwipe/`, `.unwipe/blobs/`, and `.unwipe/snapshots/` with mode `0700` (owner-only). Never leave backed-up `.env` blobs world-readable on shared machines.
- **Never leak credentials in logs, errors, or `Debug` output:**
  - Never format a raw `url::Url` or connection string into `anyhow::bail!`, `.context(...)`, `eprintln!`, or `tracing`.
  - Pass every DB URL through a dedicated `redact_url(&Url) -> String` helper that strips/masks passwords (`postgres://user:***@localhost:5432/db`) before any display or error formatting.
  - Custom structs holding connection strings or passwords MUST implement manual `fmt::Debug` that prints `[REDACTED]`.
- **No secrets in process argv:** Never pass passwords or connection URLs as CLI arguments to child processes (visible in `ps aux` / `/proc`). Use in-process drivers (`tokio-postgres`) or environment variables if a subprocess ever needs them.
- **No telemetry, no outbound network:** `unwipe` makes zero HTTP/DNS calls to external servers. Only localhost DB sockets/ports are permitted (unless `allow_remote = true`).

---

## 3. Filesystem, Durability & OS Safety
- **Same-directory atomic writes only:** Never create temp files in `/tmp` and rename into the project or `.unwipe/`—that fails with `EXDEV` across mount points. Always create temp files as siblings in the destination directory (`.unwipe_tmp_<pid>_<seq>`), call `sync_all()` on critical metadata files (`index.json`, `manifest.json`, `config.toml`), and atomically `rename()`.
- **Symlink & path-traversal defense:**
  - Always inspect with `std::fs::symlink_metadata()`—never follow symlinks when walking, hashing, deleting, or restoring.
  - Before writing or deleting any path from a manifest, reject absolute paths, `Component::ParentDir` (`..`), Windows prefix components, and any path whose canonicalized parent escapes the canonicalized project root.
- **Clean up partial state on failure:** If a snapshot or branch creation fails mid-flight (e.g., DB clone fails after files were hashed or worktree was created), clean up partial artifacts (or leave `index.json` untouched so incomplete snapshots are never visible and get collected by `prune`).
- **Preserve permissions without blindly setting setuid/setgid:** On Unix restore, mask restored file modes with `& 0o777` (strip setuid/setgid/sticky bits).

---

## 4. Subprocess & Command-Injection Defense
- **Never spawn a shell:** `sh -c`, `bash -c`, and `cmd /C` are BANNED in production code. Invoke binaries directly (`Command::new("git").args([...])`).
- **Prevent argument injection:** Never pass a user-controlled branch name, filename, or path directly to `git` without validating it does not start with `-`, and always use `--` before positional path arguments where supported.
- **Never inherit `stdout`:** Every `Command` MUST explicitly set `.stdout(Stdio::piped())` or `.stdout(Stdio::null())` and `.stderr(Stdio::piped())`.
- **Bounded output and timeouts:** Never wait indefinitely on an external process or hook pipe. Cap hook `stdin` reads at 1 MiB (`stdin.take(1_048_576)`).

---

## 5. Database & Concurrency Hardening
- **Zero SQL injection:**
  - Use bound parameters (`$1`, `?1`) for all data values.
  - Because DDL statements (`CREATE DATABASE`, `DROP DATABASE`, table `COUNT(*)`) cannot use bind parameters, validate every generated identifier against `^[a-zA-Z_][a-zA-Z0-9_]{0,62}$` and double-quote it (escaping internal `"` as `""` for introspected user table names).
- **Bounded timeouts on every DB operation:** Set an explicit `connect_timeout` (e.g., 5 seconds) on PostgreSQL connections and a 2-second cap on `pg_stat_activity` termination polling so a wedged local Postgres never hangs an agent hook indefinitely.
- **No deadlocks on `.unwipe/.lock`:** Document lock acquisition clearly. Prefer `try_lock()` in a short bounded polling loop (e.g., 10s max, 25ms sleep) over an unbounded blocking `lock()`, returning a clear error ("another unwipe process is currently running") if timed out.
- **Idempotency everywhere:** `unwipe init`, `unwipe hook install`, `unwipe prune`, and `.git/info/exclude` updates must be safe to run repeatedly with identical results.

---

## 6. Rust Systems Craftsmanship
- **Memory safety first:** Put `#![forbid(unsafe_code)]` at the crate root (`src/main.rs` / `src/lib.rs`). There is no justification for `unsafe` in `unwipe`.
- **No panics in production paths:** `.unwrap()`, `.expect()`, `panic!()`, `todo!()`, and unchecked slice indexing (`arr[i]`) are BANNED in `src/` (allowed inside `#[cfg(test)]` and `tests/`). Use `.get()`, `?`, and `.context(...)`.
- **Explicit error taxonomy:** Use `thiserror` for structured domain errors (`UnwipeError::RemoteDatabaseBlocked`, `UnwipeError::SnapshotNotFound`, `UnwipeError::AmbiguousSnapshotId`, `UnwipeError::LockTimeout`) so CLI exit codes and tests can assert exact failure modes rather than matching error strings.
- **Keep `main.rs` thin:** Put core logic in a library crate (`src/lib.rs`) so integration tests can invoke internal APIs cleanly AND test the compiled binary end-to-end.
- **Minimal dependency surface:** Do not add crates unless strictly needed; disable default features where possible (`default-features = false`) and commit `Cargo.lock` (binary crate best practice).

---

## 7. Failure-Mode & Testing Standard
A senior engineer tests the **unhappy paths** harder than the happy path. Every new module requires tests covering:
1. **Happy path** (normal snap/undo/branch/hook flow).
2. **Adversarial input** (remote DB URL blocked, `../evil` path traversal rejected, `-flag` branch name rejected, malformed hook JSON handled cleanly).
3. **Crash / dirty-state recovery** (stale `-wal`/`-shm` files, open DB connections during Postgres template clone, pre-existing user hooks in `.claude/settings.local.json`, moved `git HEAD`).
4. **Performance regression check** (assert warm file/SQLite snap and undo stay within budget).

### Pre-Commit Self-Review Gate (Mandatory Before Finishing Any Phase)
Before declaring a phase complete, verify every item:
- [ ] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --workspace` all pass.
- [ ] Zero `unsafe`, zero `.unwrap()`/`.expect()` in `src/`, zero `sh -c` calls, zero inherited child `stdout`.
- [ ] Every URL logged or placed in an error goes through `redact_url()`.
- [ ] Every new file write uses sibling temp-file + atomic rename, and `.unwipe/` is created `0700` on Unix.
- [ ] Scope matches the current phase in `PLAN.md`—zero unrequested features or refactors.

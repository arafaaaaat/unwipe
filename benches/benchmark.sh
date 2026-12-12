#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

echo "Building release binary..."
cargo build --release --quiet
BIN="$REPO_ROOT/target/release/unwipe"

TMP_ROOT="$(mktemp -d)"
PG_CONTAINER=""

cleanup() {
  if [[ -n "$PG_CONTAINER" ]]; then
    docker rm -f "$PG_CONTAINER" >/dev/null 2>&1 || true
  fi
  rm -rf "$TMP_ROOT"
}
trap cleanup EXIT

now_ms() {
  python3 -c 'import time; print(int(time.perf_counter() * 1000))'
}

time_cmd_ms() {
  local t0 t1
  t0="$(now_ms)"
  "$@" >/dev/null 2>&1
  t1="$(now_ms)"
  echo $((t1 - t0))
}

# --- 1. Workspace Files (100 files + nested .env*) + 10k-row WAL SQLite ---
SQLITE_REPO="$TMP_ROOT/sqlite_bench"
mkdir -p "$SQLITE_REPO/src" "$SQLITE_REPO/apps/web" "$SQLITE_REPO/prisma"
(
  cd "$SQLITE_REPO"
  git init -b main >/dev/null 2>&1
  printf '.env\n.env.*\nprisma/*.db*\n' > .gitignore
  printf 'API_KEY=bench-secret\n' > .env
  printf 'WEB_SECRET=nested-secret\n' > apps/web/.env.local
  for i in $(seq 1 100); do
    printf 'export const v%d = %d;\n' "$i" "$i" > "src/mod_${i}.ts"
  done
  python3 - <<'PY'
import sqlite3
conn = sqlite3.connect("prisma/dev.db")
conn.execute("PRAGMA journal_mode=WAL;")
conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL);")
conn.executemany(
    "INSERT INTO users (id, email) VALUES (?, ?)",
    [(i, f"user_{i}@example.com") for i in range(1, 10001)],
)
conn.commit()
conn.close()
PY
  git add .gitignore src >/dev/null 2>&1
  git -c user.name=Bench -c user.email=bench@example.com commit -m "seed" >/dev/null 2>&1
  "$BIN" init >/dev/null
)

COLD_SNAP_MS="$(cd "$SQLITE_REPO" && time_cmd_ms "$BIN" snap "cold")"
WARM_SNAP_MS="$(cd "$SQLITE_REPO" && time_cmd_ms "$BIN" snap "warm")"

# Mutate workspace + DROP TABLE in SQLite
(
  cd "$SQLITE_REPO"
  rm -f .env apps/web/.env.local
  printf '// corrupted\n' > src/mod_1.ts
  python3 - <<'PY'
import sqlite3
conn = sqlite3.connect("prisma/dev.db")
conn.execute("DROP TABLE users;")
conn.commit()
conn.close()
PY
)

SQLITE_UNDO_MS="$(cd "$SQLITE_REPO" && time_cmd_ms "$BIN" undo)"
RESTORED_SQLITE_ROWS="$(python3 -c "import sqlite3; c=sqlite3.connect('$SQLITE_REPO/prisma/dev.db'); print(c.execute('SELECT COUNT(*) FROM users').fetchone()[0])")"
if [[ "$RESTORED_SQLITE_ROWS" != "10000" || ! -f "$SQLITE_REPO/.env" ]]; then
  echo "ERROR: SQLite/file restore verification failed (rows=$RESTORED_SQLITE_ROWS)" >&2
  exit 1
fi

# --- 2. PostgreSQL 17 (50k rows) via Docker if available ---
PG_DUMP_MS="n/a"
PG_RESTORE_MS="n/a"
PG_UNWIPE_SNAP_MS="n/a"
PG_UNWIPE_UNDO_MS="n/a"
PG_STATUS="skipped (Docker not available)"

if command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1; then
  PG_PORT=55432
  PG_CONTAINER="unwipe_bench_pg_$$"
  docker run --rm -d \
    --name "$PG_CONTAINER" \
    -p "127.0.0.1:${PG_PORT}:5432" \
    -e POSTGRES_USER=postgres \
    -e POSTGRES_PASSWORD=postgres \
    -e POSTGRES_DB=unwipe_bench \
    postgres:17 >/dev/null

  PG_READY=0
  for _ in $(seq 1 60); do
    if docker exec "$PG_CONTAINER" psql -h 127.0.0.1 -p 5432 -U postgres -d unwipe_bench -tAc "SELECT 1" >/dev/null 2>&1; then
      PG_READY=1
      break
    fi
    sleep 0.25
  done
  if [ "$PG_READY" -ne 1 ]; then
    echo "error: PostgreSQL container '$PG_CONTAINER' did not become ready within 15s" >&2
    exit 1
  fi

  docker exec -i "$PG_CONTAINER" psql -U postgres -d unwipe_bench -v ON_ERROR_STOP=1 >/dev/null <<'SQL'
CREATE TABLE bench_users (
  id INT PRIMARY KEY,
  email TEXT NOT NULL,
  bio TEXT NOT NULL
);
INSERT INTO bench_users
SELECT g, 'user_' || g || '@example.com', repeat('x', 200)
FROM generate_series(1, 50000) AS g;
ANALYZE;
SQL

  DUMP_FILE="$TMP_ROOT/bench.sql"
  t0="$(now_ms)"
  docker exec "$PG_CONTAINER" pg_dump -U postgres -d unwipe_bench --clean --if-exists > "$DUMP_FILE"
  t1="$(now_ms)"
  PG_DUMP_MS="$((t1 - t0))"

  docker exec -i "$PG_CONTAINER" psql -U postgres -d unwipe_bench >/dev/null <<'SQL'
DROP TABLE bench_users;
SQL

  t0="$(now_ms)"
  docker exec -i "$PG_CONTAINER" psql -U postgres -d unwipe_bench < "$DUMP_FILE" >/dev/null 2>&1
  t1="$(now_ms)"
  PG_RESTORE_MS="$((t1 - t0))"

  PG_REPO="$TMP_ROOT/pg_bench"
  mkdir -p "$PG_REPO"
  (
    cd "$PG_REPO"
    git init -b main >/dev/null 2>&1
    printf '.env\n' > .gitignore
    printf 'DATABASE_URL="postgres://postgres:postgres@127.0.0.1:%d/unwipe_bench"\n' "$PG_PORT" > .env
    git add .gitignore >/dev/null 2>&1
    git -c user.name=Bench -c user.email=bench@example.com commit -m "seed" >/dev/null 2>&1
    "$BIN" init >/dev/null
  )

  PG_UNWIPE_SNAP_MS="$(cd "$PG_REPO" && time_cmd_ms "$BIN" snap "50k pg")"

  docker exec -i "$PG_CONTAINER" psql -U postgres -d unwipe_bench >/dev/null <<'SQL'
DROP TABLE bench_users;
SQL

  PG_UNWIPE_UNDO_MS="$(cd "$PG_REPO" && time_cmd_ms "$BIN" undo)"
  RESTORED_PG_ROWS="$(docker exec "$PG_CONTAINER" psql -U postgres -d unwipe_bench -tAc "SELECT COUNT(*) FROM bench_users;")"
  if [[ "$RESTORED_PG_ROWS" != "50000" ]]; then
    echo "ERROR: Postgres restore verification failed (rows=$RESTORED_PG_ROWS)" >&2
    exit 1
  fi
  PG_STATUS="ok (postgres:17, 50,000 rows)"
fi

echo ""
echo "### Release Benchmark Results ($(uname -s) $(uname -m))"
echo ""
echo "| Workload | Operation | Time (ms) |"
echo "|---|---|---|"
echo "| 100 files + nested \`.env*\` + 10k-row WAL SQLite | \`unwipe snap\` (cold) | ${COLD_SNAP_MS} ms |"
echo "| 100 files + nested \`.env*\` + 10k-row WAL SQLite | \`unwipe snap\` (warm) | ${WARM_SNAP_MS} ms |"
echo "| 100 files + nested \`.env*\` + 10k-row WAL SQLite | \`unwipe undo\` (incl. pre-undo snap) | ${SQLITE_UNDO_MS} ms |"
if [[ "$PG_UNWIPE_SNAP_MS" != "n/a" ]]; then
  echo "| PostgreSQL 17 (50,000 rows) | \`pg_dump\` | ${PG_DUMP_MS} ms |"
  echo "| PostgreSQL 17 (50,000 rows) | \`psql < dump.sql\` | ${PG_RESTORE_MS} ms |"
  echo "| PostgreSQL 17 (50,000 rows) | \`unwipe snap\` (\`template_db\`) | ${PG_UNWIPE_SNAP_MS} ms |"
  echo "| PostgreSQL 17 (50,000 rows) | \`unwipe undo\` (incl. pre-undo snap) | ${PG_UNWIPE_UNDO_MS} ms |"
fi
echo ""
echo "Postgres status: $PG_STATUS"

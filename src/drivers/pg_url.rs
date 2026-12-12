use std::collections::HashSet;
use std::fmt;

use anyhow::{Context, Result, bail};
use url::Url;

use crate::error::UnwipeError;

const PG_MAX_IDENT_BYTES: usize = 63;

const ORM_QUERY_PARAMS: &[&str] = &[
    "schema",
    "pgbouncer",
    "connection_limit",
    "pool_timeout",
    "statement_cache_size",
    "directurl",
    "pool_mode",
    "sslaccept",
    "socket_timeout",
    "single_use_connections",
];

#[derive(Clone)]
pub struct PgTarget {
    url: Url,
    pub database: String,
}

impl fmt::Debug for PgTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgTarget([REDACTED])")
    }
}

impl PgTarget {
    pub fn redacted_url(&self) -> String {
        redact_url(&self.url)
    }

    /// Canonical `(host, port, database)` key used to deduplicate shared-DB monorepo `.env*` entries.
    pub fn dedup_key(&self) -> (String, u16, String) {
        let mut query_host = None;
        let mut query_port = None;
        for (k, v) in self.url.query_pairs() {
            if k.eq_ignore_ascii_case("host") && !v.is_empty() {
                query_host = Some(v.into_owned());
            } else if k.eq_ignore_ascii_case("port")
                && let Ok(p) = v.parse::<u16>()
            {
                query_port = Some(p);
            }
        }
        let host = query_host
            .or_else(|| {
                self.url
                    .host_str()
                    .filter(|h| !h.is_empty())
                    .map(str::to_ascii_lowercase)
            })
            .unwrap_or_else(|| "localhost".to_string());
        let port = query_port.or_else(|| self.url.port()).unwrap_or(5432);
        (host, port, self.database.clone())
    }

    /// Build a connection string for `tokio-postgres`, stripping ORM-only query params
    /// and enforcing a 5-second `connect_timeout` if not already specified.
    pub fn to_tokio_postgres_conn_str(&self, db_override: Option<&str>) -> Result<String> {
        let mut cloned = self.url.clone();
        if let Some(db) = db_override {
            if !is_valid_pg_ident(db) {
                bail!("invalid PostgreSQL database identifier '{db}'");
            }
            cloned.set_path(&format!("/{db}"));
        }

        let orm_set: HashSet<&str> = ORM_QUERY_PARAMS.iter().copied().collect();
        let mut kept_pairs: Vec<(String, String)> = Vec::new();
        let mut has_connect_timeout = false;

        for (k, v) in self.url.query_pairs() {
            let lower = k.to_ascii_lowercase();
            if orm_set.contains(lower.as_str()) {
                continue;
            }
            if lower == "connect_timeout" {
                has_connect_timeout = true;
            }
            kept_pairs.push((k.into_owned(), v.into_owned()));
        }

        if !has_connect_timeout {
            kept_pairs.push(("connect_timeout".to_string(), "5".to_string()));
        }

        let mut qp = cloned.query_pairs_mut();
        qp.clear();
        for (k, v) in &kept_pairs {
            qp.append_pair(k, v);
        }
        drop(qp);

        Ok(cloned.into())
    }
}

fn is_secret_query_key(k: &str) -> bool {
    k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("sslpassword")
}

/// Mask any password (in userinfo or query parameters) before logging or formatting a URL.
pub fn redact_url(url: &Url) -> String {
    let mut cloned = url.clone();
    if cloned.password().is_some() {
        let _ = cloned.set_password(Some("***"));
    }
    let has_pw_param = cloned.query_pairs().any(|(k, _)| is_secret_query_key(&k));
    if has_pw_param {
        let pairs: Vec<(String, String)> = cloned
            .query_pairs()
            .map(|(k, v)| {
                if is_secret_query_key(&k) {
                    (k.into_owned(), "***".to_string())
                } else {
                    (k.into_owned(), v.into_owned())
                }
            })
            .collect();
        let mut qp = cloned.query_pairs_mut();
        qp.clear();
        for (k, v) in &pairs {
            qp.append_pair(k, v);
        }
        drop(qp);
    }
    // Keep '***' readable instead of percent-encoded '%2A%2A%2A' if url crate encodes '*'.
    cloned.as_str().replace("%2A%2A%2A", "***")
}

fn is_local_host_token(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    matches!(normalized.as_str(), "localhost" | "127.0.0.1" | "::1")
}

fn check_local_pg_url(url: &Url, allow_remote: bool) -> Result<()> {
    if allow_remote {
        return Ok(());
    }

    if let Some(host) = url.host_str()
        && !host.is_empty()
        && !is_local_host_token(host)
        && !host.to_ascii_lowercase().starts_with("%2f")
    {
        return Err(UnwipeError::RemoteDatabaseBlocked {
            host: host.to_string(),
        }
        .into());
    }

    // Also block libpq `?host=...` / `?hostaddr=...` query overrides targeting non-local hosts.
    for (k, v) in url.query_pairs() {
        if k.eq_ignore_ascii_case("host") {
            let val = v.trim();
            if !val.starts_with('/') && !is_local_host_token(val) {
                return Err(UnwipeError::RemoteDatabaseBlocked {
                    host: val.to_string(),
                }
                .into());
            }
        } else if k.eq_ignore_ascii_case("hostaddr") {
            let val = v.trim();
            if !matches!(val, "127.0.0.1" | "::1") {
                return Err(UnwipeError::RemoteDatabaseBlocked {
                    host: val.to_string(),
                }
                .into());
            }
        }
    }

    Ok(())
}

/// Strictly parse a PostgreSQL URL using `url::Url` and enforce the localhost-only safety guard.
/// Never echoes the raw input string in error messages.
pub fn parse_and_validate_pg_url(raw: &str, allow_remote: bool) -> Result<PgTarget> {
    let url = Url::parse(raw.trim()).map_err(|_| {
        anyhow::anyhow!("invalid PostgreSQL connection URL (check scheme, host, and database)")
    })?;

    if !matches!(url.scheme(), "postgres" | "postgresql") {
        bail!(
            "unsupported database URL scheme '{}'; expected postgres:// or postgresql://",
            url.scheme()
        );
    }

    check_local_pg_url(&url, allow_remote)?;

    let segs: Vec<&str> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() > 1 {
        bail!(
            "PostgreSQL URL '{}' contains unexpected extra path segments",
            redact_url(&url)
        );
    }
    let db = segs.first().copied().unwrap_or("").trim();
    if db.is_empty() || db.contains('\0') {
        bail!(
            "PostgreSQL URL '{}' is missing a target database name",
            redact_url(&url)
        );
    }

    let database = db.to_string();
    Ok(PgTarget { url, database })
}

/// Rewrite ONLY the database path segment in a PostgreSQL URL while preserving credentials, host, port,
/// and all original query parameters (including `?schema=public&pgbouncer=true`).
pub fn rewrite_url_database(raw: &str, new_db: &str) -> Result<String> {
    if !is_valid_pg_ident(new_db) {
        bail!("invalid target PostgreSQL database identifier '{new_db}'");
    }
    let mut url =
        Url::parse(raw.trim()).map_err(|_| anyhow::anyhow!("invalid PostgreSQL connection URL"))?;
    if !matches!(url.scheme(), "postgres" | "postgresql") {
        bail!(
            "unsupported database URL scheme '{}'; expected postgres:// or postgresql://",
            url.scheme()
        );
    }
    url.set_path(&format!("/{new_db}"));
    Ok(url.into())
}

/// Check `^[a-zA-Z_][a-zA-Z0-9_]{0,62}$` for PostgreSQL's 63-byte identifier limit.
pub fn is_valid_pg_ident(ident: &str) -> bool {
    let bytes = ident.as_bytes();
    if bytes.is_empty() || bytes.len() > PG_MAX_IDENT_BYTES {
        return false;
    }
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// Sanitize and deterministically truncate a generated PostgreSQL DB name to <= 63 bytes
/// matching `^[a-zA-Z_][a-zA-Z0-9_]{0,62}$`.
pub fn sanitize_pg_db_name(raw: &str) -> String {
    let mut clean = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            clean.push(ch);
        } else if !clean.ends_with('_') {
            clean.push('_');
        }
    }

    let trimmed = clean.trim_matches('_');
    let normalized = if trimmed.is_empty() {
        "unwipe_db".to_string()
    } else if trimmed.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
        format!("db_{trimmed}")
    } else {
        trimmed.to_string()
    };

    if normalized.len() <= PG_MAX_IDENT_BYTES {
        return normalized;
    }

    let digest = blake3::hash(normalized.as_bytes());
    let b = digest.as_bytes();
    let suffix = format!(
        "_{:02x}{:02x}{:02x}",
        b.first().copied().unwrap_or(0),
        b.get(1).copied().unwrap_or(0),
        b.get(2).copied().unwrap_or(0)
    );
    let max_prefix = PG_MAX_IDENT_BYTES - suffix.len();
    let prefix = normalized
        .get(..max_prefix)
        .unwrap_or(&normalized)
        .trim_end_matches('_');
    let prefix = if prefix.is_empty() { "db" } else { prefix };
    format!("{prefix}{suffix}")
}

/// Double-quote a PostgreSQL identifier, escaping internal `"` as `""`.
pub fn quote_pg_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

pub fn quote_pg_qualified(schema: &str, table: &str) -> String {
    format!("{}.{}", quote_pg_ident(schema), quote_pg_ident(table))
}

/// Validate a generated PostgreSQL identifier strictly before DDL interpolation, then quote it.
pub fn validate_and_quote_generated_db(db_name: &str) -> Result<String> {
    if !is_valid_pg_ident(db_name) {
        bail!(
            "generated PostgreSQL database identifier '{}' violates ^[a-zA-Z_][a-zA-Z0-9_]{{0,62}}$",
            db_name
        );
    }
    Ok(quote_pg_ident(db_name))
}

pub fn parse_pg_major_version_num(raw: &str) -> Result<u32> {
    raw.trim()
        .parse::<u32>()
        .with_context(|| format!("invalid PostgreSQL server_version_num '{raw}'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_remote_hosts_unless_allowed() {
        for url in [
            "postgres://user:secret@ep-cool.us-east-2.aws.neon.tech:5432/neondb",
            "postgresql://admin:pw@mydb.c12345.us-west-2.rds.amazonaws.com:5432/prod",
            "postgres://postgres:pw@db.xyz.supabase.co:5432/postgres",
            "postgres://postgres:pw@localhost:5432/app?host=evil.neon.tech",
            "postgres://postgres:pw@localhost:5432/app?hostaddr=54.1.2.3",
        ] {
            let err = parse_and_validate_pg_url(url, false).unwrap_err();
            assert!(
                matches!(
                    err.downcast_ref::<UnwipeError>(),
                    Some(UnwipeError::RemoteDatabaseBlocked { .. })
                ),
                "expected RemoteDatabaseBlocked for {url}, got {err}"
            );
            assert!(
                !err.to_string().contains("secret") && !err.to_string().contains("pw"),
                "error leaked password: {err}"
            );
            assert!(parse_and_validate_pg_url(url, true).is_ok());
        }

        for local in [
            "postgres://postgres:secret@localhost:5432/app",
            "postgres://postgres:secret@127.0.0.1:5432/app",
            "postgres://postgres:secret@[::1]:5432/app",
            "postgres:///app?host=/var/run/postgresql",
            "postgres://postgres:secret@localhost/app?host=/var/run/postgresql",
            "postgres://postgres:secret@%2Fvar%2Frun%2Fpostgresql/app",
            "postgres:///app",
        ] {
            let target = parse_and_validate_pg_url(local, false)
                .unwrap_or_else(|e| panic!("expected local {local} to pass: {e}"));
            assert_eq!(target.database, "app");
            assert_eq!(format!("{target:?}"), "PgTarget([REDACTED])");
        }
    }

    #[test]
    fn redacts_passwords_everywhere() {
        let u = Url::parse(
            "postgres://alice:super_secret_pw@localhost:5432/app?schema=public&password=q_pw&sslpassword=key_pw",
        )
        .unwrap();
        let r = redact_url(&u);
        assert!(
            !r.contains("super_secret_pw") && !r.contains("q_pw") && !r.contains("key_pw"),
            "redacted leaked password: {r}"
        );
        assert!(r.contains("alice:***@localhost:5432/app"));
        assert!(r.contains("password=***"));
        assert!(r.contains("sslpassword=***"));
    }

    #[test]
    fn rejects_extra_path_segments_in_pg_url() {
        let err =
            parse_and_validate_pg_url("postgres://postgres:secret@localhost:5432/app/extra", false)
                .unwrap_err();
        assert!(err.to_string().contains("extra path segments"));
        assert!(!err.to_string().contains("secret"));
    }

    #[test]
    fn strips_orm_params_for_tokio_postgres_and_preserves_on_rewrite() {
        let raw = "postgres://postgres:pw@localhost:5432/app?schema=public&pgbouncer=true&connection_limit=10&sslmode=disable&pool_timeout=30&directUrl=postgres://x";
        let target = parse_and_validate_pg_url(raw, false).unwrap();

        let conn_str = target.to_tokio_postgres_conn_str(None).unwrap();
        assert!(!conn_str.contains("schema="));
        assert!(!conn_str.contains("pgbouncer="));
        assert!(!conn_str.contains("connection_limit="));
        assert!(!conn_str.contains("pool_timeout="));
        assert!(!conn_str.contains("directUrl="));
        assert!(conn_str.contains("sslmode=disable"));
        assert!(conn_str.contains("connect_timeout=5"));

        let rewritten = rewrite_url_database(raw, "app_wt_feat").unwrap();
        assert!(rewritten.contains("/app_wt_feat?"));
        assert!(rewritten.contains("schema=public"));
        assert!(rewritten.contains("pgbouncer=true"));
        assert!(rewritten.contains("connection_limit=10"));
    }

    #[test]
    fn truncates_long_db_names_within_63_bytes_deterministically() {
        let long_a = "very_long_microservice_database_name_exceeding_postgresql_limit_alpha";
        let long_b = "very_long_microservice_database_name_exceeding_postgresql_limit_beta";
        let sa = sanitize_pg_db_name(long_a);
        let sb = sanitize_pg_db_name(long_b);
        assert!(sa.len() <= 63);
        assert!(sb.len() <= 63);
        assert!(is_valid_pg_ident(&sa));
        assert!(is_valid_pg_ident(&sb));
        assert_ne!(sa, sb);
        assert_eq!(sa, sanitize_pg_db_name(long_a));

        let digit_start = sanitize_pg_db_name("123_my-db");
        assert!(is_valid_pg_ident(&digit_start));
        assert!(digit_start.starts_with("db_"));
    }

    #[test]
    fn quotes_and_escapes_sql_identifiers() {
        assert_eq!(
            quote_pg_ident("user\"data; DROP TABLE x;"),
            "\"user\"\"data; DROP TABLE x;\""
        );
        assert_eq!(
            quote_pg_qualified("public", "my\"table"),
            "\"public\".\"my\"\"table\""
        );
        assert!(validate_and_quote_generated_db("unwipe_20261212_a3f9").is_ok());
        assert!(validate_and_quote_generated_db("bad; DROP DATABASE x").is_err());
    }

    #[test]
    fn builds_canonical_dedup_keys_for_shared_monorepo_targets() {
        let a = parse_and_validate_pg_url(
            "postgres://postgres:pw@LOCALHOST:5432/app?schema=public",
            false,
        )
        .unwrap();
        let b =
            parse_and_validate_pg_url("postgresql://other:pw@localhost/app?pgbouncer=true", false)
                .unwrap();
        let c = parse_and_validate_pg_url("postgres://localhost:5433/app", false).unwrap();
        assert_eq!(a.dedup_key(), b.dedup_key());
        assert_ne!(a.dedup_key(), c.dedup_key());
    }
}

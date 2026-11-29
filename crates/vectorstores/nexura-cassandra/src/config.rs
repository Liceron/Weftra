//! Connection and schema configuration.

use std::fmt;
use std::time::Duration;

/// Consistency level used for ordinary statements (ANN queries always use `LOCAL_ONE`, the only
/// level Cassandra 5 accepts for them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConsistencyLevel {
    /// `ONE`.
    One,
    /// `LOCAL_ONE`.
    LocalOne,
    /// `QUORUM`.
    Quorum,
    /// `LOCAL_QUORUM` (default).
    #[default]
    LocalQuorum,
    /// `ALL`.
    All,
}

/// Where and how to reach Cassandra. The password is masked by `Debug`.
#[derive(Clone)]
pub struct CassandraConfig {
    /// Contact points as `host` or `host:port` (port defaults to 9042).
    pub contact_points: Vec<String>,
    /// `PasswordAuthenticator` user name.
    pub username: Option<String>,
    /// `PasswordAuthenticator` password.
    pub password: Option<String>,
    /// Keyspace holding the collection tables (sanitized to `[a-z0-9_]`).
    pub keyspace: String,
    /// Run `CREATE KEYSPACE IF NOT EXISTS` (SimpleStrategy) in `ensure_collection`.
    pub create_keyspace: bool,
    /// Replication factor used when creating the keyspace.
    pub replication_factor: u32,
    /// Prefix of collection tables (sanitized, at most 8 characters, never empty).
    pub table_prefix: String,
    /// Consistency for non-ANN statements.
    pub consistency: ConsistencyLevel,
    /// TCP connect timeout.
    pub connect_timeout: Duration,
    /// Per-request timeout.
    pub request_timeout: Duration,
    /// Concurrent INSERTs per `upsert` call.
    pub write_concurrency: usize,
    /// Opt-in exact fallback for filters SAI cannot express: scan up to this many rows and apply
    /// `Filter::matches` client-side. `0` (default) disables it: such filters are `Validation` errors.
    pub client_side_scan_limit: usize,
}

/// Default contact point.
pub const DEFAULT_CONTACT_POINT: &str = "127.0.0.1:9042";

impl fmt::Debug for CassandraConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CassandraConfig")
            .field("contact_points", &self.contact_points)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("keyspace", &self.keyspace)
            .field("create_keyspace", &self.create_keyspace)
            .field("replication_factor", &self.replication_factor)
            .field("table_prefix", &self.table_prefix)
            .field("consistency", &self.consistency)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("write_concurrency", &self.write_concurrency)
            .field("client_side_scan_limit", &self.client_side_scan_limit)
            .finish()
    }
}

/// Lowercase and keep `[a-z0-9_]`; everything else becomes `_`.
pub(crate) fn sanitize_ident(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

fn normalize_point(p: &str) -> String {
    let p = p.trim();
    match p.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => p.to_string(),
        _ => format!("{p}:9042"),
    }
}

impl Default for CassandraConfig {
    fn default() -> Self {
        Self::new([DEFAULT_CONTACT_POINT])
    }
}

impl CassandraConfig {
    /// Config for `contact_points`, keyspace `nexura`, prefix `nx_`, no auth, replication factor 1,
    /// `LOCAL_QUORUM`, 10 s connect / 30 s request timeouts, strict (no client-side) filtering.
    pub fn new<I, S>(contact_points: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut points: Vec<String> = contact_points.into_iter().map(|p| normalize_point(p.as_ref())).filter(|p| p != ":9042").collect();
        if points.is_empty() {
            points.push(DEFAULT_CONTACT_POINT.into());
        }
        Self {
            contact_points: points,
            username: None,
            password: None,
            keyspace: "nexura".into(),
            create_keyspace: true,
            replication_factor: 1,
            table_prefix: "nx_".into(),
            consistency: ConsistencyLevel::default(),
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
            write_concurrency: 16,
            client_side_scan_limit: 0,
        }
    }

    /// Use `PasswordAuthenticator` credentials.
    pub fn with_credentials(mut self, user: impl Into<String>, password: impl Into<String>) -> Self {
        self.username = Some(user.into());
        self.password = Some(password.into());
        self
    }

    /// Set the keyspace (sanitized, at most 40 characters; never empty).
    pub fn with_keyspace(mut self, ks: impl AsRef<str>) -> Self {
        let mut s = sanitize_ident(ks.as_ref());
        s.truncate(40);
        self.keyspace = if s.is_empty() { "nexura".into() } else { s };
        self
    }

    /// Whether `ensure_collection` creates the keyspace when missing.
    pub fn with_create_keyspace(mut self, yes: bool) -> Self {
        self.create_keyspace = yes;
        self
    }

    /// Replication factor for a created keyspace (minimum 1).
    pub fn with_replication_factor(mut self, n: u32) -> Self {
        self.replication_factor = n.max(1);
        self
    }

    /// Set the table prefix (sanitized, at most 8 characters; never empty).
    pub fn with_table_prefix(mut self, p: impl AsRef<str>) -> Self {
        let mut s = sanitize_ident(p.as_ref());
        s.truncate(8);
        self.table_prefix = if s.is_empty() { "nx_".into() } else { s };
        self
    }

    /// Set the consistency level of non-ANN statements.
    pub fn with_consistency(mut self, c: ConsistencyLevel) -> Self {
        self.consistency = c;
        self
    }

    /// Set the connect and request timeouts.
    pub fn with_timeouts(mut self, connect: Duration, request: Duration) -> Self {
        self.connect_timeout = connect;
        self.request_timeout = request;
        self
    }

    /// Concurrent INSERTs per upsert (1..=256).
    pub fn with_write_concurrency(mut self, n: usize) -> Self {
        self.write_concurrency = n.clamp(1, 256);
        self
    }

    /// Enable the exact client-side filter fallback with a row cap (0 disables).
    pub fn with_client_side_scan_limit(mut self, rows: usize) -> Self {
        self.client_side_scan_limit = rows;
        self
    }

    /// Read `CASSANDRA_CONTACT_POINTS` (comma separated), `CASSANDRA_USERNAME`,
    /// `CASSANDRA_PASSWORD` and `CASSANDRA_KEYSPACE`.
    pub fn from_env() -> Self {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// Like [`from_env`](Self::from_env) with an injectable lookup.
    pub fn from_env_with(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let points = get("CASSANDRA_CONTACT_POINTS").unwrap_or_else(|| DEFAULT_CONTACT_POINT.into());
        let mut c = Self::new(points.split(',').filter(|p| !p.trim().is_empty()));
        if let Some(u) = get("CASSANDRA_USERNAME") {
            c.username = Some(u);
            c.password = get("CASSANDRA_PASSWORD");
        }
        if let Some(k) = get("CASSANDRA_KEYSPACE") {
            c = c.with_keyspace(k);
        }
        c
    }

    /// Secret strings that must never appear in error messages.
    pub(crate) fn secrets(&self) -> Vec<&str> {
        self.password.iter().map(String::as_str).filter(|s| !s.is_empty()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_masks_password() {
        let c = CassandraConfig::default().with_credentials("cassandra", "s3cret");
        let d = format!("{c:?}");
        assert!(!d.contains("s3cret"), "{d}");
        assert!(d.contains("cassandra") && d.contains("***"), "{d}");
    }

    #[test]
    fn contact_points_get_default_port() {
        let c = CassandraConfig::new(["db1", "db2:9142", " "]);
        assert_eq!(c.contact_points, vec!["db1:9042", "db2:9142"]);
        assert_eq!(CassandraConfig::new(Vec::<String>::new()).contact_points, vec![DEFAULT_CONTACT_POINT]);
    }

    #[test]
    fn env_lookup() {
        let c = CassandraConfig::from_env_with(|k| match k {
            "CASSANDRA_CONTACT_POINTS" => Some("a, b:1".into()),
            "CASSANDRA_USERNAME" => Some("u".into()),
            "CASSANDRA_PASSWORD" => Some("p".into()),
            "CASSANDRA_KEYSPACE" => Some("My-KS".into()),
            _ => None,
        });
        assert_eq!(c.contact_points, vec!["a:9042", "b:1"]);
        assert_eq!((c.username.as_deref(), c.password.as_deref()), (Some("u"), Some("p")));
        assert_eq!(c.keyspace, "my_ks");
        let d = CassandraConfig::from_env_with(|_| None);
        assert_eq!(d.contact_points, vec![DEFAULT_CONTACT_POINT]);
        assert!(d.username.is_none());
    }

    #[test]
    fn builders_sanitize() {
        let c = CassandraConfig::default().with_table_prefix("Prefix;DROP").with_keyspace("").with_write_concurrency(0).with_replication_factor(0);
        assert_eq!(c.table_prefix, "prefix_d");
        assert_eq!(c.keyspace, "nexura");
        assert_eq!((c.write_concurrency, c.replication_factor), (1, 1));
        assert_eq!(CassandraConfig::default().with_table_prefix("").table_prefix, "nx_");
        assert_eq!(CassandraConfig::default().client_side_scan_limit, 0);
    }
}

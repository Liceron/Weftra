//! Postgres and MySQL connectors (feature `sql`).
//!
//! * `postgres`: real driver on `sqlx`; `query` runs inside `BEGIN READ ONLY` and reads at most
//!   `max_rows + 1` rows (the extra row proves truncation); `execute` runs one statement.
//! * `mysql`: the same operations over the [`SqlDriver`] trait with `START TRANSACTION READ ONLY`.
//!   Without the `mysql` cargo feature no MySQL driver is bundled (like the Python original) and
//!   the host injects a [`SqlDriverFactory`]; with it, `SqlConnector::mysql_sqlx()` is a ready
//!   connector over sqlx's MySQL backend (see [`super::mysql`]).
//!
//! The DSN is a credential (`database_dsn`). Its host is resolved once, every address is
//! validated by the outbound policy and the factory receives the validated IP to connect to.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::connector::{Call, Connector, OpDef};
use crate::error::{ConnectorError, Result};
use crate::http::result_data;
use crate::params::{Field, ParamSpec, Params};
use crate::security::{resolve_validated, Resolver, SystemResolver};
use crate::sqlgate::{assert_single_read_statement, assert_single_statement, dsn_host, Dialect, DEFAULT_MAX_ROWS, HARD_MAX_ROWS};

/// Rows returned by a driver; `truncated` is set when more than `max_rows` existed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SqlRows {
    /// Column names.
    pub columns: Vec<String>,
    /// Row values.
    pub rows: Vec<Vec<Value>>,
    /// More rows existed than `max_rows`.
    pub truncated: bool,
}

/// Minimal async database driver the connector depends on.
#[async_trait]
pub trait SqlDriver: Send {
    /// Run a read-only statement inside a read-only transaction (`read_only_sql` opens it for the
    /// dialect, e.g. `START TRANSACTION READ ONLY`), reading at most `max_rows + 1` rows.
    async fn fetch(&mut self, sql: &str, args: &[Value], max_rows: usize, timeout: Duration, read_only_sql: &str) -> Result<SqlRows>;
    /// Run a write statement and return the affected row count.
    async fn execute(&mut self, sql: &str, args: &[Value], timeout: Duration) -> Result<u64>;
    /// Release the connection.
    async fn close(self: Box<Self>);
}

/// Opens driver connections. `pinned_ip` is the validated address to connect to (never
/// re-resolve `server_name`); TLS must be verified against `server_name`.
#[async_trait]
pub trait SqlDriverFactory: Send + Sync {
    /// Connect.
    async fn connect(&self, dsn: &str, pinned_ip: IpAddr, server_name: &str) -> Result<Box<dyn SqlDriver>>;
}

/// A SQL connector for one dialect.
pub struct SqlConnector {
    dialect: Dialect,
    factory: Arc<dyn SqlDriverFactory>,
    ops: Vec<OpDef>,
    module_id: &'static str,
    title: &'static str,
    description: &'static str,
    default_port: u16,
    read_only_sql: &'static str,
}

fn ops() -> Vec<OpDef> {
    vec![
        OpDef::read(
            "query",
            "Run one read-only SQL statement (row-capped)",
            ParamSpec::new(vec![
                Field::string("sql").range(1, 20000).required(),
                Field::array("args", crate::params::Item::Any).max(100).default(json!([])),
                Field::integer("max_rows").range(1, HARD_MAX_ROWS).default(json!(DEFAULT_MAX_ROWS)),
            ]),
        ),
        OpDef::write(
            "execute",
            "Run one write statement",
            ParamSpec::new(vec![Field::string("sql").range(1, 20000).required(), Field::array("args", crate::params::Item::Any).max(100).default(json!([]))]),
        ),
    ]
}

impl SqlConnector {
    /// Postgres over a custom driver factory.
    pub fn postgres_with(factory: Arc<dyn SqlDriverFactory>) -> Self {
        Self {
            dialect: Dialect::Postgres,
            factory,
            ops: ops(),
            module_id: "nexura.connectors.postgres",
            title: "Postgres",
            description: "Postgres via sqlx. Credential is the DSN. Queries run read-only with a row cap.",
            default_port: 5432,
            read_only_sql: "BEGIN READ ONLY",
        }
    }

    /// Postgres over the bundled sqlx driver.
    pub fn postgres() -> Self {
        Self::postgres_with(Arc::new(SqlxPostgresFactory))
    }

    /// MySQL over a host-supplied driver factory (the bundled sqlx driver is `mysql_sqlx`, feature `mysql`).
    pub fn mysql(factory: Arc<dyn SqlDriverFactory>) -> Self {
        Self {
            dialect: Dialect::Mysql,
            factory,
            ops: ops(),
            module_id: "nexura.connectors.mysql",
            title: "MySQL",
            description: "MySQL over the SqlDriver trait (inject a SqlDriverFactory, or use the bundled sqlx driver with the `mysql` feature). Credential is the DSN.",
            default_port: 3306,
            read_only_sql: "START TRANSACTION READ ONLY",
        }
    }
}

#[async_trait]
impl Connector for SqlConnector {
    fn module_id(&self) -> &str {
        self.module_id
    }
    fn title(&self) -> &str {
        self.title
    }
    fn description(&self) -> &str {
        self.description
    }
    fn credential_type(&self) -> &str {
        "database_dsn"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        let sql = if op.write { assert_single_statement(p.req_str("sql")?, self.dialect)? } else { assert_single_read_statement(p.req_str("sql")?, self.dialect)? };
        let dsn = call.secret.clone();
        let host = dsn_host(&dsn)?;
        let port = url::Url::parse(&dsn).ok().and_then(|u| u.port()).unwrap_or(self.default_port);
        let resolver: Arc<dyn Resolver> = call.env.resolver.clone().unwrap_or_else(|| Arc::new(SystemResolver));
        let ips = resolve_validated(&host, port, &call.http.allowed_hosts, resolver.as_ref()).await?;
        let timeout = call.http.timeout;
        let args: Vec<Value> = p.arr("args").cloned().unwrap_or_default();
        let mut driver = self.factory.connect(&dsn, ips[0], &host).await?;
        let result = if op.write {
            match tokio::time::timeout(timeout, driver.execute(&sql, &args, timeout)).await {
                Err(_) => Err(ConnectorError::indeterminate("write timed out; outcome unknown")),
                Ok(Err(e)) => Err(e),
                Ok(Ok(n)) => Ok(result_data(json!({"rows_affected": n}), None, false)),
            }
        } else {
            let max_rows = p.int_or("max_rows", DEFAULT_MAX_ROWS).clamp(1, HARD_MAX_ROWS) as usize;
            match tokio::time::timeout(timeout, driver.fetch(&sql, &args, max_rows, timeout, self.read_only_sql)).await {
                Err(_) => Err(ConnectorError::timeout("query timed out")),
                Ok(Err(e)) => Err(e),
                Ok(Ok(out)) => {
                    let n = out.rows.len().min(max_rows);
                    let rows: Vec<Vec<Value>> = out.rows.into_iter().take(max_rows).collect();
                    Ok(result_data(json!({"columns": out.columns, "rows": rows, "row_count": n}), None, out.truncated))
                }
            }
        };
        driver.close().await;
        result
    }
}

// ---- in-memory driver (tests and examples) ----------------------------------------------------------------

/// Everything an [`InMemorySqlDriver`] records.
#[derive(Debug, Default)]
pub struct DriverLog {
    /// Connections: `(dsn host, pinned ip)`.
    pub connects: Vec<(String, IpAddr)>,
    /// Reads: `(sql, args, read_only_sql)`.
    pub reads: Vec<(String, Vec<Value>, String)>,
    /// Writes: `(sql, args)`.
    pub writes: Vec<(String, Vec<Value>)>,
    /// Number of `close` calls.
    pub closed: usize,
}

/// Fake driver: canned rows, records every statement (shared log across connections).
#[derive(Clone, Default)]
pub struct InMemorySqlDriver {
    /// Column names returned by reads.
    pub columns: Vec<String>,
    /// Rows returned by reads (cut to `max_rows`).
    pub rows: Vec<Vec<Value>>,
    /// Affected rows returned by writes.
    pub affected: u64,
    /// Artificial latency (to exercise timeouts).
    pub delay: Duration,
    /// Shared log.
    pub log: Arc<parking_lot::Mutex<DriverLog>>,
}

#[async_trait]
impl SqlDriver for InMemorySqlDriver {
    async fn fetch(&mut self, sql: &str, args: &[Value], max_rows: usize, _timeout: Duration, read_only_sql: &str) -> Result<SqlRows> {
        self.log.lock().reads.push((sql.to_string(), args.to_vec(), read_only_sql.to_string()));
        tokio::time::sleep(self.delay).await;
        Ok(SqlRows { columns: self.columns.clone(), rows: self.rows.iter().take(max_rows).cloned().collect(), truncated: self.rows.len() > max_rows })
    }
    async fn execute(&mut self, sql: &str, args: &[Value], _timeout: Duration) -> Result<u64> {
        self.log.lock().writes.push((sql.to_string(), args.to_vec()));
        tokio::time::sleep(self.delay).await;
        Ok(self.affected)
    }
    async fn close(self: Box<Self>) {
        self.log.lock().closed += 1;
    }
}

#[async_trait]
impl SqlDriverFactory for InMemorySqlDriver {
    async fn connect(&self, _dsn: &str, pinned_ip: IpAddr, server_name: &str) -> Result<Box<dyn SqlDriver>> {
        self.log.lock().connects.push((server_name.to_string(), pinned_ip));
        Ok(Box::new(self.clone()))
    }
}

// ---- sqlx Postgres driver -----------------------------------------------------------------------------------

/// Factory for the bundled sqlx Postgres driver.
///
/// The connection goes to the validated IP. With `sslmode=verify-full` sqlx must verify the
/// certificate against the host *name*, which it cannot do when handed an IP, so in that one mode
/// the (already validated) host name is used and sqlx resolves it again (a documented, narrow
/// rebinding window); every other mode connects to the pinned IP.
pub struct SqlxPostgresFactory;

struct SqlxPostgres {
    conn: sqlx::PgConnection,
}

pub(crate) fn map_sqlx(e: sqlx::Error) -> ConnectorError {
    match &e {
        sqlx::Error::Database(d) => match d.code().as_deref() {
            Some("28P01") | Some("28000") => ConnectorError::auth_failed("database rejected the credential"),
            Some(code) => ConnectorError::upstream(format!("database error (SQLSTATE {code})")),
            None => ConnectorError::upstream("database error"),
        },
        sqlx::Error::PoolTimedOut => ConnectorError::timeout("database timed out"),
        sqlx::Error::Io(_) | sqlx::Error::Tls(_) => ConnectorError::transport("database connection failed"),
        _ => ConnectorError::upstream("database error"),
    }
}

#[async_trait]
impl SqlDriverFactory for SqlxPostgresFactory {
    async fn connect(&self, dsn: &str, pinned_ip: IpAddr, server_name: &str) -> Result<Box<dyn SqlDriver>> {
        use sqlx::postgres::{PgConnectOptions, PgSslMode};
        use sqlx::ConnectOptions;
        let opts: PgConnectOptions = dsn.parse().map_err(|_| ConnectorError::invalid_params("credential is not a valid Postgres URL"))?;
        let opts = if matches!(opts.get_ssl_mode(), PgSslMode::VerifyFull) { opts.host(server_name) } else { opts.host(&pinned_ip.to_string()) };
        let conn = tokio::time::timeout(Duration::from_secs(10), opts.connect())
            .await
            .map_err(|_| ConnectorError::timeout("database connection timed out"))?
            .map_err(map_sqlx)?;
        Ok(Box::new(SqlxPostgres { conn }))
    }
}

type PgQuery<'q> = sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>;

/// Bind one JSON argument with its natural Postgres type (cast placeholders, e.g. `$1::int`,
/// when the column type differs).
fn bind_json<'q>(q: PgQuery<'q>, v: &'q Value) -> PgQuery<'q> {
    match v {
        Value::Null => q.bind(None::<String>),
        Value::Bool(b) => q.bind(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => q.bind(i),
            None => q.bind(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => q.bind(s.as_str()),
        other => q.bind(sqlx::types::Json(other.clone())),
    }
}

/// Decode a binary Postgres `numeric` to its decimal string.
pub fn decode_numeric(b: &[u8]) -> Option<String> {
    if b.len() < 8 {
        return None;
    }
    let rd = |i: usize| i16::from_be_bytes([b[i], b[i + 1]]);
    let (ndigits, weight, sign, dscale) = (rd(0) as usize, rd(2) as i32, u16::from_be_bytes([b[4], b[5]]), rd(6).max(0) as usize);
    if sign == 0xC000 {
        return Some("NaN".into());
    }
    if b.len() < 8 + ndigits * 2 {
        return None;
    }
    // value = sum(digit[i] * 10000^(weight - i))
    let digit_at = |pos: i32| -> i16 {
        let idx = weight - pos;
        if idx >= 0 && (idx as usize) < ndigits {
            rd(8 + idx as usize * 2)
        } else {
            0
        }
    };
    let mut int_part = String::new();
    if weight < 0 {
        int_part.push('0');
    } else {
        for pos in (0..=weight).rev() {
            let d = digit_at(pos);
            if int_part.is_empty() {
                int_part = d.to_string();
            } else {
                int_part.push_str(&format!("{d:04}"));
            }
        }
    }
    let mut frac = String::new();
    let mut pos = -1;
    while frac.len() < dscale {
        frac.push_str(&format!("{:04}", digit_at(pos)));
        pos -= 1;
    }
    frac.truncate(dscale);
    let neg = sign == 0x4000;
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.push_str(&int_part);
    if dscale > 0 {
        s.push('.');
        s.push_str(&frac);
    }
    Some(s)
}

fn pg_value(row: &sqlx::postgres::PgRow, i: usize) -> Value {
    use sqlx::{Column, Row, TypeInfo, ValueRef};
    let raw = match row.try_get_raw(i) {
        Ok(r) => r,
        Err(_) => return Value::Null,
    };
    if raw.is_null() {
        return Value::Null;
    }
    let ty = row.columns()[i].type_info().name().to_ascii_uppercase();
    macro_rules! get {
        ($t:ty, $f:expr) => {
            row.try_get::<$t, _>(i).map($f).unwrap_or(Value::Null)
        };
    }
    match ty.as_str() {
        "BOOL" => get!(bool, Value::Bool),
        "INT2" => get!(i16, |v| json!(v)),
        "INT4" => get!(i32, |v| json!(v)),
        "INT8" => get!(i64, |v| json!(v)),
        "FLOAT4" => get!(f32, |v| json!(v)),
        "FLOAT8" => get!(f64, |v| json!(v)),
        "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" | "CHAR" | "\"CHAR\"" => get!(String, Value::String),
        "JSON" | "JSONB" => get!(Value, |v| v),
        "UUID" => get!(uuid::Uuid, |v| json!(v.to_string())),
        "TIMESTAMPTZ" => get!(chrono::DateTime<chrono::Utc>, |v| json!(v.to_rfc3339())),
        "TIMESTAMP" => get!(chrono::NaiveDateTime, |v| json!(v.to_string())),
        "DATE" => get!(chrono::NaiveDate, |v| json!(v.to_string())),
        "TIME" => get!(chrono::NaiveTime, |v| json!(v.to_string())),
        "NUMERIC" => raw.as_bytes().ok().and_then(decode_numeric).map_or(Value::Null, Value::String),
        "BYTEA" => get!(Vec<u8>, |v| json!(hex::encode(v))),
        other => row.try_get::<String, _>(i).map(Value::String).unwrap_or_else(|_| json!(format!("<unsupported type {other}>"))),
    }
}

/// Statements `DECLARE ... CURSOR` accepts (SELECT / WITH / VALUES / TABLE).
fn cursorable(sql: &str) -> bool {
    let t = sql.trim_start().trim_start_matches('(').trim_start().to_ascii_lowercase();
    ['s', 'w', 'v', 't'].contains(&t.chars().next().unwrap_or(' ')) && ["select", "with", "values", "table"].iter().any(|k| t.starts_with(k))
}

async fn pg_fetch(conn: &mut sqlx::PgConnection, sql: &str, args: &[Value], max_rows: usize, read_only_sql: &str) -> Result<SqlRows> {
    use sqlx::{Column, Row};
    sqlx::query(read_only_sql).execute(&mut *conn).await.map_err(map_sqlx)?;
    let outcome: std::result::Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> = if cursorable(sql) {
        // Server-side cursor (as asyncpg does): at most max_rows + 1 rows ever cross the wire.
        let declare = format!("DECLARE nexura_cur NO SCROLL CURSOR FOR {sql}");
        async {
            let mut q = sqlx::query(&declare);
            for a in args {
                q = bind_json(q, a);
            }
            q.execute(&mut *conn).await?;
            let fetch = format!("FETCH FORWARD {} FROM nexura_cur", max_rows + 1);
            sqlx::query(&fetch).fetch_all(&mut *conn).await
        }
        .await
    } else {
        // SHOW / EXPLAIN cannot be declared as cursors; their results are small. Stop reading
        // after max_rows + 1 rows.
        async {
            use futures::TryStreamExt;
            let mut q = sqlx::query(sql);
            for a in args {
                q = bind_json(q, a);
            }
            let mut stream = q.fetch(&mut *conn);
            let mut rows = Vec::new();
            while rows.len() <= max_rows {
                match stream.try_next().await? {
                    Some(r) => rows.push(r),
                    None => break,
                }
            }
            Ok(rows)
        }
        .await
    };
    // always leave the (read-only) transaction, whatever happened
    let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
    let rows = outcome.map_err(map_sqlx)?;
    let truncated = rows.len() > max_rows;
    let columns: Vec<String> = rows.first().map(|r| r.columns().iter().map(|c| c.name().to_string()).collect()).unwrap_or_default();
    let out: Vec<Vec<Value>> = rows.iter().take(max_rows).map(|r| (0..r.columns().len()).map(|i| pg_value(r, i)).collect()).collect();
    Ok(SqlRows { columns, rows: out, truncated })
}

async fn pg_execute(conn: &mut sqlx::PgConnection, sql: &str, args: &[Value]) -> Result<u64> {
    let mut q = sqlx::query(sql);
    for a in args {
        q = bind_json(q, a);
    }
    q.execute(&mut *conn).await.map(|r| r.rows_affected()).map_err(map_sqlx)
}

#[async_trait]
impl SqlDriver for SqlxPostgres {
    async fn fetch(&mut self, sql: &str, args: &[Value], max_rows: usize, _timeout: Duration, read_only_sql: &str) -> Result<SqlRows> {
        pg_fetch(&mut self.conn, sql, args, max_rows, read_only_sql).await
    }

    async fn execute(&mut self, sql: &str, args: &[Value], _timeout: Duration) -> Result<u64> {
        pg_execute(&mut self.conn, sql, args).await
    }

    async fn close(self: Box<Self>) {
        use sqlx::Connection;
        let _ = self.conn.close().await;
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    fn numeric(ndigits: i16, weight: i16, sign: u16, dscale: i16, digits: &[i16]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(ndigits.to_be_bytes());
        b.extend(weight.to_be_bytes());
        b.extend(sign.to_be_bytes());
        b.extend(dscale.to_be_bytes());
        for d in digits {
            b.extend(d.to_be_bytes());
        }
        b
    }

    #[test]
    fn cursor_eligibility() {
        assert!(cursorable("SELECT 1"));
        assert!(cursorable("  (select 1) union (select 2)"));
        assert!(cursorable("with x as (select 1) select * from x"));
        assert!(cursorable("VALUES (1)"));
        assert!(cursorable("table t"));
        assert!(!cursorable("SHOW server_version"));
        assert!(!cursorable("EXPLAIN SELECT 1"));
    }

    #[test]
    fn numeric_decoding() {
        assert_eq!(decode_numeric(&numeric(2, 0, 0, 2, &[123, 4500])).as_deref(), Some("123.45"));
        assert_eq!(decode_numeric(&numeric(1, -1, 0, 4, &[1])).as_deref(), Some("0.0001"));
        assert_eq!(decode_numeric(&numeric(2, 1, 0, 0, &[1, 2345])).as_deref(), Some("12345"));
        assert_eq!(decode_numeric(&numeric(1, 1, 0, 0, &[5])).as_deref(), Some("50000"));
        assert_eq!(decode_numeric(&numeric(0, 0, 0, 0, &[])).as_deref(), Some("0"));
        assert_eq!(decode_numeric(&numeric(1, 0, 0x4000, 0, &[7])).as_deref(), Some("-7"));
        assert_eq!(decode_numeric(&numeric(0, 0, 0xC000, 0, &[])).as_deref(), Some("NaN"));
        assert_eq!(decode_numeric(&numeric(1, 0, 0, 1, &[5])).as_deref(), Some("5.0"));
        assert_eq!(decode_numeric(&[0, 1]), None);
    }
}

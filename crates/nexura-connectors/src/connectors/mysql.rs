//! Bundled MySQL driver (feature `mysql`) over sqlx's MySQL backend.
//!
//! Plugs into the same [`SqlDriver`] seam as Postgres:
//!
//! * `query` runs inside `START TRANSACTION READ ONLY` (statement text comes from the connector,
//!   already gated by the single-read-statement tokenizer), binds JSON arguments as `?`
//!   parameters (binary protocol, never string interpolation), reads **at most `max_rows + 1`**
//!   rows (the extra row proves truncation) and always ends with `ROLLBACK`.
//! * `execute` runs one statement in autocommit mode and reports the affected rows.
//! * The connection goes to the validated IP. With `ssl-mode=verify_identity` sqlx must verify
//!   the certificate against the host *name*, which it cannot do when handed an IP, so in that
//!   one mode the (already validated) host name is used and sqlx resolves it again (a documented,
//!   narrow rebinding window); every other mode connects to the pinned IP. The default sqlx mode
//!   is `PREFERRED`; put `?ssl-mode=required` (or stricter) in the DSN to refuse plaintext.
//! * MySQL has no server-side cursors on the plain protocol: rows beyond `max_rows + 1` are not
//!   buffered here, but the server still streams them and the client discards the remainder
//!   before `ROLLBACK`. The connector-level timeout bounds that work.
//!
//! Decoding: integers (signed/unsigned), `BOOLEAN`, floats, `DECIMAL` (exact decimal string),
//! text/enum/set, `JSON`, `DATE`/`TIME`/`DATETIME`/`TIMESTAMP` (ISO strings; `TIMESTAMP` is UTC
//! RFC 3339), `YEAR`; binary types as lower-case hex, except in `SHOW` / `EXPLAIN` / `DESCRIBE` results (MySQL reports their
//! names with the binary charset) where they are text; `BIT`/`GEOMETRY` as lower-case hex.

use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::mysql::{MySqlConnectOptions, MySqlRow, MySqlSslMode};
use sqlx::{Column, ConnectOptions, Connection, Executor, Row, TypeInfo, ValueRef};

use super::sql::{map_sqlx, SqlConnector, SqlDriver, SqlDriverFactory, SqlRows};
use crate::error::{ConnectorError, Result};

impl SqlConnector {
    /// MySQL over the bundled sqlx driver (feature `mysql`).
    pub fn mysql_sqlx() -> Self {
        Self::mysql(std::sync::Arc::new(SqlxMysqlFactory))
    }
}

/// Factory for the bundled sqlx MySQL driver.
pub struct SqlxMysqlFactory;

struct SqlxMysql {
    conn: sqlx::MySqlConnection,
}

#[async_trait]
impl SqlDriverFactory for SqlxMysqlFactory {
    async fn connect(&self, dsn: &str, pinned_ip: IpAddr, server_name: &str) -> Result<Box<dyn SqlDriver>> {
        let opts: MySqlConnectOptions = dsn.parse().map_err(|_| ConnectorError::invalid_params("credential is not a valid MySQL URL"))?;
        let opts = if matches!(opts.get_ssl_mode(), MySqlSslMode::VerifyIdentity) { opts.host(server_name) } else { opts.host(&pinned_ip.to_string()) };
        let conn = tokio::time::timeout(Duration::from_secs(10), opts.connect()).await.map_err(|_| ConnectorError::timeout("database connection timed out"))?.map_err(map_sqlx)?;
        Ok(Box::new(SqlxMysql { conn }))
    }
}

type MyQuery<'q> = sqlx::query::Query<'q, sqlx::MySql, sqlx::mysql::MySqlArguments>;

/// Bind one JSON argument with its natural MySQL type.
fn bind_json<'q>(q: MyQuery<'q>, v: &'q Value) -> MyQuery<'q> {
    match v {
        Value::Null => q.bind(None::<String>),
        Value::Bool(b) => q.bind(*b),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => q.bind(i),
            (None, Some(u)) => q.bind(u),
            _ => q.bind(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => q.bind(s.as_str()),
        other => q.bind(sqlx::types::Json(other.clone())),
    }
}

/// True for statements whose result columns MySQL reports with the binary charset although they hold names
/// (`SHOW ...`, `EXPLAIN`, `DESCRIBE`): their binary columns are decoded as text.
fn metadata_statement(sql: &str) -> bool {
    let first: String = sql.trim_start().trim_start_matches('(').trim_start().chars().take_while(|c| c.is_ascii_alphabetic()).collect::<String>().to_ascii_lowercase();
    matches!(first.as_str(), "show" | "explain" | "describe" | "desc")
}

/// A finite float as the shortest JSON number (`f32` goes through its decimal form so `1.1` stays `1.1`).
fn float_json(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
}

/// The value as text regardless of its declared type (DECIMAL and unknown types arrive as
/// length-encoded text on the wire, so an unchecked `String` decode reads them exactly).
fn raw_text(row: &MySqlRow, i: usize) -> Option<String> {
    row.try_get_unchecked::<String, _>(i).ok()
}

fn my_value(row: &MySqlRow, i: usize, text_binary: bool) -> Value {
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
            row.try_get::<$t, _>(i).map($f).ok()
        };
    }
    let decoded: Option<Value> = match ty.as_str() {
        "BOOLEAN" => get!(bool, Value::Bool),
        "TINYINT" | "SMALLINT" | "INT" | "MEDIUMINT" | "BIGINT" => get!(i64, |v| json!(v)),
        "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "INT UNSIGNED" | "MEDIUMINT UNSIGNED" | "BIGINT UNSIGNED" => get!(u64, |v| json!(v)),
        "YEAR" => get!(u16, |v| json!(v)),
        "FLOAT" => get!(f32, |v| float_json(v.to_string().parse::<f64>().unwrap_or(f64::from(v)))),
        "DOUBLE" => get!(f64, float_json),
        // exact decimal text straight off the wire (the binary protocol sends DECIMAL as a string)
        "DECIMAL" => raw_text(row, i).map(Value::String),
        "VARCHAR" | "CHAR" | "TEXT" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" | "ENUM" | "SET" => get!(String, Value::String),
        "JSON" => get!(Value, |v| v),
        "DATE" => get!(chrono::NaiveDate, |v| json!(v.to_string())),
        "DATETIME" => get!(chrono::NaiveDateTime, |v| json!(v.to_string())),
        "TIMESTAMP" => get!(chrono::DateTime<chrono::Utc>, |v| json!(v.to_rfc3339())),
        "TIME" => get!(sqlx::mysql::types::MySqlTime, |v| json!(v.to_string())),
        // `SHOW` / `EXPLAIN` report names with the binary charset: those are text, genuine binary columns are hex
        "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" if text_binary => get!(Vec<u8>, |v| json!(String::from_utf8_lossy(&v))),
        "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" | "BIT" | "GEOMETRY" => get!(Vec<u8>, |v| json!(hex::encode(v))),
        _ => None,
    };
    decoded.unwrap_or_else(|| match raw_text(row, i) {
        Some(s) => Value::String(s),
        None => json!(format!("<unsupported type {ty}>")),
    })
}

async fn my_fetch(conn: &mut sqlx::MySqlConnection, sql: &str, args: &[Value], max_rows: usize, read_only_sql: &str) -> Result<SqlRows> {
    use futures::TryStreamExt;
    // plain `&str` executes on the text protocol, which accepts START TRANSACTION
    conn.execute(read_only_sql).await.map_err(map_sqlx)?;
    let outcome: std::result::Result<Vec<MySqlRow>, sqlx::Error> = async {
        let mut q = sqlx::query(sql).persistent(false);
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
    .await;
    // always leave the (read-only) transaction, whatever happened
    let _ = conn.execute("ROLLBACK").await;
    let rows = outcome.map_err(map_sqlx)?;
    let truncated = rows.len() > max_rows;
    let text_binary = metadata_statement(sql);
    let columns: Vec<String> = rows.first().map(|r| r.columns().iter().map(|c| c.name().to_string()).collect()).unwrap_or_default();
    let out: Vec<Vec<Value>> = rows.iter().take(max_rows).map(|r| (0..r.columns().len()).map(|i| my_value(r, i, text_binary)).collect()).collect();
    Ok(SqlRows { columns, rows: out, truncated })
}

#[async_trait]
impl SqlDriver for SqlxMysql {
    async fn fetch(&mut self, sql: &str, args: &[Value], max_rows: usize, _timeout: Duration, read_only_sql: &str) -> Result<SqlRows> {
        my_fetch(&mut self.conn, sql, args, max_rows, read_only_sql).await
    }

    async fn execute(&mut self, sql: &str, args: &[Value], _timeout: Duration) -> Result<u64> {
        let mut q = sqlx::query(sql).persistent(false);
        for a in args {
            q = bind_json(q, a);
        }
        q.execute(&mut self.conn).await.map(|r| r.rows_affected()).map_err(map_sqlx)
    }

    async fn close(self: Box<Self>) {
        // a connection abandoned mid-result may need to drain; never let that hang the caller
        let _ = tokio::time::timeout(Duration::from_secs(2), self.conn.close()).await;
    }
}

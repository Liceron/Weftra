//! `SQLComponent`: one read-only SQL statement against a PostgreSQL, MySQL / MariaDB or SQLite database. PostgreSQL
//! and MySQL go through the `nexura-connectors` SQL connector (read-only transaction, row cap, single-statement gate,
//! SSRF-pinned connect); SQLite files are opened read-only below the host's file root.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::TryStreamExt;
use nexura_connectors::connectors::sql::{SqlConnector, SqlDriver, SqlDriverFactory, SqlRows, SqlxPostgresFactory};
use nexura_connectors::security::Resolver;
use nexura_connectors::sqlgate::{assert_single_read_statement, dsn_host, Dialect, HARD_MAX_ROWS};
use nexura_connectors::{invoke, ConnectorConfig, ConnectorEnv, InvokeContext, Outcome, StaticCredentials};
use weftra_core::value::Table;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Map, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteRow};
use sqlx::{Column, ConnectOptions, Connection, Executor, Row, Statement, TypeInfo, ValueRef};

use crate::options::BuiltinOptions;
use crate::util::*;

/// Credential reference under which the component's DSN is handed to the connector.
const CREDENTIAL_REF: &str = "flow-sql-database";

/// The database family of a connection URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Db {
    /// PostgreSQL.
    Postgres,
    /// MySQL / MariaDB.
    Mysql,
    /// SQLite file or `:memory:`.
    Sqlite,
}

/// Classify a connection URL by its scheme.
pub(crate) fn db_of(dsn: &str) -> Option<Db> {
    let l = dsn.trim().to_ascii_lowercase();
    if l.starts_with("postgres://") || l.starts_with("postgresql://") {
        Some(Db::Postgres)
    } else if l.starts_with("mysql://") || l.starts_with("mariadb://") {
        Some(Db::Mysql)
    } else if l.starts_with("sqlite:") {
        Some(Db::Sqlite)
    } else {
        None
    }
}

/// `SQLComponent`: run one read-only query and return the rows as a table.
pub struct SqlComponent {
    opts: BuiltinOptions,
    postgres: Arc<dyn SqlDriverFactory>,
    mysql: Option<Arc<dyn SqlDriverFactory>>,
    resolver: Option<Arc<dyn Resolver>>,
}

impl SqlComponent {
    /// Create the component using the bundled Postgres and MySQL drivers.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts, postgres: Arc::new(SqlxPostgresFactory), mysql: None, resolver: None }
    }

    /// Create the component over a host-supplied PostgreSQL driver factory.
    pub fn with_factory(opts: BuiltinOptions, factory: Arc<dyn SqlDriverFactory>) -> Self {
        Self { opts, postgres: factory, mysql: None, resolver: None }
    }

    /// Use `factory` for MySQL URLs instead of the bundled sqlx driver.
    pub fn with_mysql_factory(mut self, factory: Arc<dyn SqlDriverFactory>) -> Self {
        self.mysql = Some(factory);
        self
    }

    /// Resolve database hosts with `resolver` instead of the operating system (the outbound address policy still
    /// applies to every address it returns).
    pub fn with_resolver(mut self, resolver: Arc<dyn Resolver>) -> Self {
        self.resolver = Some(resolver);
        self
    }

    async fn run_remote(&self, ctx: &ComponentContext, db: Db, dsn: &str, query: &str, max_rows: i64) -> Result<Vec<Map<String, Value>>, ComponentError> {
        let creds = Arc::new(StaticCredentials::new().with(CREDENTIAL_REF, "database_dsn", dsn));
        let mut env = ConnectorEnv::new(creds);
        if let Some(r) = &self.resolver {
            env = env.with_resolver(r.clone());
        }
        let connector = match db {
            Db::Postgres => SqlConnector::postgres_with(self.postgres.clone()),
            _ => match &self.mysql {
                Some(f) => SqlConnector::mysql(f.clone()),
                None => SqlConnector::mysql_sqlx(),
            },
        };
        let cfg = ConnectorConfig::with_ref(CREDENTIAL_REF);
        let mut invoke_ctx = InvokeContext::default();
        if !self.opts.network.block_private_hosts {
            // only the DSN's host name can be allow-listed; IP literals stay blocked by the connector's policy
            let host = dsn_host(dsn).map_err(|_| ComponentError::build("Database URL is not a valid database URL"))?;
            invoke_ctx.allowed_hosts = vec![host];
        }
        let input = json!({"operation": "query", "params": {"sql": query, "max_rows": max_rows}});
        ctx.check_cancelled()?;
        match invoke(&connector, &env, &cfg, &invoke_ctx, &input).await {
            Outcome::Success { outputs, .. } => {
                let data = outputs.get("data").cloned().unwrap_or(Value::Null);
                let columns: Vec<String> = data.get("columns").and_then(Value::as_array).map(|c| c.iter().map(json_to_string).collect()).unwrap_or_default();
                Ok(data
                    .get("rows")
                    .and_then(Value::as_array)
                    .map(|rows| {
                        rows.iter()
                            .map(|r| {
                                let cells = r.as_array().cloned().unwrap_or_default();
                                columns.iter().zip(cells).map(|(c, v)| (c.clone(), v)).collect()
                            })
                            .collect()
                    })
                    .unwrap_or_default())
            }
            Outcome::Failure { message, .. } | Outcome::Indeterminate { message } => Err(ComponentError::build(message)),
        }
    }

    async fn run_sqlite(&self, dsn: &str, query: &str, max_rows: i64) -> Result<Vec<Map<String, Value>>, ComponentError> {
        let sql = assert_single_read_statement(query, Dialect::Generic).map_err(|e| ComponentError::build(e.to_string()))?;
        let target = sqlite_target(&self.opts, dsn)?;
        let mut driver = SqliteDriver::open(&target).await.map_err(|e| ComponentError::build(e.to_string()))?;
        let cap = max_rows.clamp(1, HARD_MAX_ROWS) as usize;
        let out = driver.fetch(&sql, &[], cap, Duration::from_secs(30), "").await;
        Box::new(driver).close().await;
        let out = out.map_err(|e| ComponentError::build(e.to_string()))?;
        Ok(out.rows.into_iter().take(cap).map(|r| out.columns.iter().cloned().zip(r).collect()).collect())
    }
}

/// Where a SQLite URL points: memory, or a canonical path inside the file root.
fn sqlite_target(opts: &BuiltinOptions, dsn: &str) -> Result<Option<PathBuf>, ComponentError> {
    let rest = dsn.trim().get("sqlite:".len()..).unwrap_or("");
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let path = rest.split(['?', '#']).next().unwrap_or("");
    if path.is_empty() || path == ":memory:" || path == "/:memory:" {
        return Ok(None);
    }
    if opts.file_root.is_none() {
        return Err(ComponentError::build("SQLite database files can only be opened when the host configured a file root"));
    }
    opts.resolve_server_path(path).map(Some)
}

/// Read-only SQLite driver over sqlx.
struct SqliteDriver {
    conn: sqlx::SqliteConnection,
}

impl SqliteDriver {
    async fn open(path: &Option<PathBuf>) -> nexura_connectors::error::Result<Self> {
        use nexura_connectors::error::ConnectorError;
        let opts = match path {
            Some(p) => SqliteConnectOptions::new().filename(p).read_only(true).create_if_missing(false),
            None => SqliteConnectOptions::new().in_memory(true),
        };
        let mut conn = tokio::time::timeout(Duration::from_secs(10), opts.connect())
            .await
            .map_err(|_| ConnectorError::timeout("database connection timed out"))?
            .map_err(|_| ConnectorError::invalid_params("cannot open the SQLite database"))?;
        conn.execute("PRAGMA query_only = ON").await.map_err(|_| ConnectorError::invalid_params("cannot configure the SQLite connection"))?;
        Ok(Self { conn })
    }
}

fn sqlite_cell(row: &SqliteRow, i: usize) -> Value {
    let Ok(raw) = row.try_get_raw(i) else { return Value::Null };
    if raw.is_null() {
        return Value::Null;
    }
    let ty = raw.type_info().name().to_ascii_uppercase();
    match ty.as_str() {
        "INTEGER" | "INT" | "INT8" | "BIGINT" | "SMALLINT" | "TINYINT" | "MEDIUMINT" => row.try_get::<i64, _>(i).map(Value::from).unwrap_or(Value::Null),
        "REAL" | "FLOAT" | "DOUBLE" | "NUMERIC" | "DECIMAL" => row.try_get::<f64, _>(i).map(Value::from).unwrap_or(Value::Null),
        "BOOLEAN" | "BOOL" => row.try_get::<bool, _>(i).map(Value::from).unwrap_or(Value::Null),
        "BLOB" => row.try_get::<Vec<u8>, _>(i).map(|b| Value::String(format!("0x{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>()))).unwrap_or(Value::Null),
        _ => row.try_get::<String, _>(i).map(Value::String).or_else(|_| row.try_get::<i64, _>(i).map(Value::from)).or_else(|_| row.try_get::<f64, _>(i).map(Value::from)).unwrap_or(Value::Null),
    }
}

#[async_trait]
impl SqlDriver for SqliteDriver {
    async fn fetch(&mut self, sql: &str, args: &[Value], max_rows: usize, _timeout: Duration, _read_only_sql: &str) -> nexura_connectors::error::Result<SqlRows> {
        use nexura_connectors::error::ConnectorError;
        let mut q = sqlx::query(sql);
        for a in args {
            q = match a {
                Value::Null => q.bind(None::<String>),
                Value::Bool(b) => q.bind(*b),
                Value::Number(n) => match n.as_i64() {
                    Some(i) => q.bind(i),
                    None => q.bind(n.as_f64().unwrap_or(f64::NAN)),
                },
                Value::String(s) => q.bind(s.as_str()),
                other => q.bind(other.to_string()),
            };
        }
        let mut stream = q.fetch(&mut self.conn);
        let (mut columns, mut rows, mut truncated) = (Vec::new(), Vec::new(), false);
        while let Some(row) = stream.try_next().await.map_err(|e| ConnectorError::invalid_params(format!("query failed: {}", e.to_string().chars().take(200).collect::<String>())))? {
            if rows.len() >= max_rows {
                truncated = true;
                break;
            }
            if columns.is_empty() {
                columns = row.columns().iter().map(|c| c.name().to_owned()).collect();
            }
            rows.push((0..row.columns().len()).map(|i| sqlite_cell(&row, i)).collect());
        }
        drop(stream);
        if columns.is_empty() {
            if let Ok(stmt) = (&mut self.conn).prepare(sql).await {
                columns = stmt.columns().iter().map(|c| c.name().to_owned()).collect();
            }
        }
        Ok(SqlRows { columns, rows, truncated })
    }

    async fn execute(&mut self, _sql: &str, _args: &[Value], _timeout: Duration) -> nexura_connectors::error::Result<u64> {
        Err(nexura_connectors::error::ConnectorError::invalid_params("SQLite connections are read-only"))
    }

    async fn close(self: Box<Self>) {
        let _ = self.conn.close().await;
    }
}

#[async_trait]
impl Component for SqlComponent {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("SQLComponent", "SQL Database", "data_source")
            .icon("database")
            .description("Run a read-only SQL query against a PostgreSQL, MySQL or SQLite database.")
            .keywords(&["sql", "database", "query", "db", "fetch"])
            .input(InputSpec::secret("database_url", "Database URL").required().info("Connection string: postgres://user:password@host:port/database, mysql://user:password@host:port/database or sqlite:path (SQLite files are opened read-only inside the host's file root)."))
            .input(InputSpec::multiline("query", "SQL Query").tool_mode().required().info("One SELECT (or other read-only) statement."))
            .input(InputSpec::bool("include_columns", "Include Columns").value(json!(true)).tool_mode().advanced())
            .input(InputSpec::bool("add_error", "Add Error").value(json!(false)).tool_mode().advanced().info("If True, the error will be added to the result"))
            .input(InputSpec::int("max_rows", "Max Rows").value(json!(100)).advanced().info("Row cap for the result."))
            .output(OutputDef::new("run_sql_query", "Result Table", &["DataFrame", "Table"]).method("run_sql_query").no_tool())
    }

    async fn run_output(&self, _output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let dsn = secret_opt(ctx, "database_url").ok_or_else(|| ComponentError::build("Database URL is required"))?;
        let query = opt(ctx, "query")?.ok_or_else(|| ComponentError::build("SQL Query is required"))?;
        let max_rows = int_or(ctx, "max_rows", 100)?;
        let db = db_of(&dsn).ok_or_else(|| ComponentError::build("Database URL must start with postgres://, postgresql://, mysql://, mariadb:// or sqlite:"))?;
        let rows = match db {
            Db::Sqlite => self.run_sqlite(&dsn, &query, max_rows).await?,
            Db::Mysql => self.run_remote(ctx, db, &dsn.replacen("mariadb://", "mysql://", 1), &query, max_rows).await?,
            Db::Postgres => self.run_remote(ctx, db, &dsn, &query, max_rows).await?,
        };
        ctx.set_status(json!(format!("{} rows", rows.len())));
        Ok(FlowValue::Table(Table::from_rows(rows)))
    }
}

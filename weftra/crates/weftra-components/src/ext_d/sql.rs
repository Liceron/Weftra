//! `SQLDatabase` (a connection handle) and `WatsonxDataPresto` (read-only Presto queries over the Presto REST client
//! protocol).
//!
//! Sources: request shapes, field names and response mapping follow the Langflow component (MIT) named by each row of spec 10
//! 1.6.4; where the vendor documentation was opened to confirm an endpoint, its URL is cited below. Anything not listed
//! as confirmed was NOT checked against the vendor's own documentation.
//!
//! The Presto client protocol (`POST /v1/statement`, `X-Presto-*` headers, `nextUri`) and IBM's `ibmlhapikey` user are
//! implemented from the Langflow component and the `presto-python-client` behaviour; the Presto documentation page was not opened.

use base64::Engine as _;
use nexura_connectors::sqlgate::{assert_single_statement, Dialect};
use nexura_core::http::{HttpRequest, Method};
use weftra_core::{ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use regex::Regex;
use serde_json::{json, Map, Value};
use futures::future::BoxFuture;
use weftra_core::wire::FrontendNode;
use weftra_core::RefreshContext;
use std::time::Duration;

use super::kit::*;
use crate::options::BuiltinOptions;
use crate::util::*;

// ---------------------------------------------------------------------------------------------
// SQLDatabase
// ---------------------------------------------------------------------------------------------

fn sqldatabase_template() -> ComponentTemplate {
    tpl("SQLDatabase", "SQLDatabase", "langchain_utilities", "LangChain", "SQL Database")
        .input(InputSpec::str("uri", "URI").required().info("URI to the database."))
        .output(OutputDef::new("SQLDatabase", "SQLDatabase", &["SQLDatabase"]).method("build_sqldatabase"))
}

handler!(sqldatabase_run, |o, c, _out| {
    let mut uri = need(c, "uri", "URI")?;
    if let Some(rest) = uri.strip_prefix("postgres://") {
        uri = format!("postgresql://{rest}");
    }
    let mut u = url::Url::parse(&uri).map_err(|_| ComponentError::build("The database URI is not valid"))?;
    let dialect = u.scheme().split('+').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(dialect.as_str(), "postgresql" | "mysql" | "mariadb" | "sqlite") {
        return Err(ComponentError::build(format!("Unsupported database scheme '{}'; use postgresql, mysql, mariadb or sqlite", u.scheme())));
    }
    if dialect != "sqlite" {
        let host = u.host_str().ok_or_else(|| ComponentError::build("The database URI has no host"))?;
        if o.network.block_private_hosts && host_is_private(host) {
            return Err(ComponentError::build(format!("Connections to private or local host '{host}' are blocked")));
        }
    }
    if u.password().is_some() {
        let _ = u.set_password(Some("*****"));
    }
    // the handle carries the redacted URI only: the password is never part of a flow value
    Ok(FlowValue::Json(json!({"type": "SQLDatabase", "dialect": dialect, "uri": u.to_string(), "handle": uuid::Uuid::new_v4().to_string()})))
});

// ---------------------------------------------------------------------------------------------
// WatsonxDataPresto
// ---------------------------------------------------------------------------------------------

const DEFAULT_API_KEY_USERNAME: &str = "ibmlhapikey";
const MAX_ROWS_CAP: i64 = 1_000_000;

fn presto_template() -> ComponentTemplate {
    tpl(
        "WatsonxDataPresto",
        "IBM watsonx.data Presto",
        "ibm",
        "WatsonxData",
        "Execute a SQL query on an IBM watsonx.data Presto engine (Iceberg lakehouse, federated sources, Confluent Tableflow tables) and return the result as a DataFrame.",
    )
    .keywords(&["ibm", "watsonx", "watsonx.data", "presto", "sql", "lakehouse", "iceberg", "streamhouse"])
    .input(InputSpec::str("host", "Presto Host").required().info("Presto engine host name (from the watsonx.data engine details, without scheme or port)."))
    .input(InputSpec::int("port", "Port").value(json!(443)).required())
    .input(InputSpec::str("catalog", "Catalog").info("Default catalog for unqualified table names (for example iceberg_data)."))
    .input(InputSpec::str("schema_name", "Schema").info("Default schema for unqualified table names."))
    .input(dropdown("auth_mode", "Authentication", &["api_key", "basic"], "api_key").real_time_refresh().info("api_key: IBM Cloud IAM API key as the password for user ibmlhapikey. basic: user name and password."))
    .input(InputSpec::str("username", "User Name").value(json!(DEFAULT_API_KEY_USERNAME)).info("Presto user. For api_key authentication use ibmlhapikey."))
    .input(InputSpec::secret("api_key", "IBM Cloud API Key").info("IBM Cloud IAM API key (api_key authentication)."))
    .input(InputSpec::secret("password", "Password").hidden().info("Password for basic authentication."))
    .input(InputSpec::multiline("query", "SQL Query").required().tool_mode().info("Presto SQL to run, for example SELECT * FROM iceberg_data.sales.orders"))
    .input(InputSpec::int("max_rows", "Max Rows").value(json!(10_000)).advanced().info("Maximum rows returned (capped at 1000000)."))
    .input(InputSpec::bool("verify_ssl", "Verify SSL Certificate").value(json!(true)).info("Disable only for development against a self-signed endpoint.").advanced())
    .input(InputSpec::str("ssl_ca_file", "SSL CA Certificate").advanced().info("Path (or https URL) of the CA bundle for watsonx.data software instances."))
    .input(InputSpec::int("request_timeout", "Request Timeout (seconds)").value(json!(60)).advanced())
    .output(OutputDef::new("result_table", "Result Table", FRAME).method("run_query"))
}

/// Presto SQL must be one read-only statement: SELECT / WITH / VALUES / SHOW / DESCRIBE, or EXPLAIN of a read.
fn assert_read_only(sql: &str) -> Result<(), ComponentError> {
    let one = assert_single_statement(sql, Dialect::Generic).map_err(|e| ComponentError::build(e.to_string()))?;
    let lower = one.trim_start().to_ascii_lowercase();
    let kw: String = lower.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    let read_only = match kw.as_str() {
        "select" | "with" | "values" | "show" | "describe" | "desc" => true,
        "explain" => {
            // EXPLAIN ANALYZE runs the statement it explains: refuse anything that could write
            let masked = Regex::new(r#"'(?:[^']|'')*'|"(?:[^"]|"")*""#).expect("static regex").replace_all(&lower, "''");
            !Regex::new(r"\b(insert|update|delete|drop|create|alter|truncate|merge|grant|revoke|call)\b").expect("static regex").is_match(&masked)
        }
        _ => false,
    };
    if read_only {
        Ok(())
    } else {
        Err(ComponentError::build("Only read-only queries are allowed (SELECT, WITH, VALUES, SHOW, DESCRIBE, EXPLAIN)."))
    }
}

/// BigQuery SQL from a flow must be one `SELECT` / `WITH` statement (quoted strings and `backtick` identifiers are
/// masked before the statement separator and the leading keyword are checked).
#[cfg(feature = "vertex")]
pub(crate) fn assert_read_only_bq(sql: &str) -> Result<(), ComponentError> {
    let masked = Regex::new(r#"'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|`[^`]*`"#).expect("static regex").replace_all(sql, "_").into_owned();
    if masked.contains('\'') || masked.contains('"') || masked.contains('`') {
        return Err(ComponentError::build("The SQL contains an unterminated string or identifier."));
    }
    let body = masked.trim().trim_end_matches(';').trim();
    if body.contains(';') {
        return Err(ComponentError::build("Only a single SQL statement is allowed."));
    }
    let kw: String = body.trim_start_matches('(').trim_start().to_ascii_lowercase().chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    if matches!(kw.as_str(), "select" | "with") {
        Ok(())
    } else {
        Err(ComponentError::build("Only read-only queries are allowed (SELECT or WITH)."))
    }
}

fn unique_columns(cols: Vec<String>) -> Vec<String> {
    let mut seen: std::collections::HashMap<String, usize> = Default::default();
    let mut out: Vec<String> = Vec::new();
    for c in cols {
        let n = seen.get(&c).copied().unwrap_or(0);
        seen.insert(c.clone(), n + 1);
        let mut name = if n == 0 { c.clone() } else { format!("{c}_{n}") };
        while n > 0 && seen.contains_key(&name) {
            name.push('_');
        }
        if n > 0 {
            seen.insert(name.clone(), 1);
        }
        out.push(name);
    }
    out
}

handler!(presto_run, |o, c, _out| {
    let query = need(c, "query", "SQL Query")?;
    assert_read_only(&query)?;
    let host = need(c, "host", "Presto Host")?;
    if !host.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-')) {
        return Err(ComponentError::build("Presto Host must be a bare host name (no scheme, port or path)"));
    }
    let port = int_or(c, "port", 443)?;
    if !(1..=65535).contains(&port) {
        return Err(ComponentError::build("Port must be between 1 and 65535"));
    }
    let base = format!("https://{host}:{port}");
    let origin = check_user_url(o, &base, "https")?;
    let (user, secret) = if text_or(c, "auth_mode", "api_key")? == "basic" {
        let u = opt(c, "username")?;
        let p = secret_opt(c, "password");
        match (u, p) {
            (Some(u), Some(p)) => (u, p),
            _ => return Err(ComponentError::build("User Name and Password are required for basic authentication.")),
        }
    } else {
        (opt(c, "username")?.unwrap_or_else(|| DEFAULT_API_KEY_USERNAME.to_owned()), need_secret(c, "api_key", "IBM Cloud API Key")?)
    };
    let max_rows = int_or(c, "max_rows", 10_000)?.clamp(1, MAX_ROWS_CAP) as usize;
    let timeout = Duration::from_secs(int_or(c, "request_timeout", 60)?.max(1) as u64);
    let auth = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{secret}")));
    let secrets = [secret.as_str(), auth.as_str()];
    let apply = |mut r: HttpRequest| {
        r = r.header("Authorization", auth.clone()).header("X-Presto-User", user.clone()).header("X-Presto-Source", "weftra").header("Accept", "application/json").timeout(Some(timeout));
        r
    };
    let mut first = apply(HttpRequest::new(Method::Post, format!("{base}/v1/statement"))).header("Content-Type", "text/plain; charset=utf-8").body(query.into_bytes());
    if let Some(cat) = opt(c, "catalog")? {
        first = first.header("X-Presto-Catalog", cat);
    }
    if let Some(sch) = opt(c, "schema_name")? {
        first = first.header("X-Presto-Schema", sch);
    }
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Value> = Vec::new();
    let mut req = first;
    let mut polls = 0usize;
    loop {
        let v = json_call(o, c, req, "watsonx.data Presto", &secrets).await?;
        if let Some(e) = v.get("error") {
            let msg = e.get("message").map(jstr).unwrap_or_else(|| "query failed".into());
            return Err(ComponentError::build(format!("watsonx.data Presto query failed: {}", scrub(&msg, &secrets))));
        }
        if columns.is_empty() {
            if let Some(cols) = v.get("columns").and_then(Value::as_array) {
                columns = unique_columns(cols.iter().map(|x| field(x, "name")).collect());
            }
        }
        if let Some(data) = v.get("data").and_then(Value::as_array) {
            for r in data {
                if rows.len() < max_rows {
                    rows.push(r.clone());
                }
            }
        }
        let next = v.get("nextUri").and_then(Value::as_str).map(str::to_owned);
        let Some(next) = next else { break };
        // credentials must never follow a redirect to another host
        let n = url::Url::parse(&next).map_err(|_| ComponentError::build("Presto returned an invalid nextUri"))?;
        if n.origin() != origin.origin() {
            return Err(ComponentError::build("Presto returned a nextUri on another host"));
        }
        if rows.len() >= max_rows {
            let _ = send(o, c, apply(HttpRequest::new(Method::Delete, next)), &secrets).await;
            break;
        }
        polls += 1;
        if polls > 100_000 {
            return Err(ComponentError::build("Presto query did not finish"));
        }
        pause(c, Duration::from_millis(100)).await?;
        req = apply(HttpRequest::get(next));
    }
    let out: Vec<Value> = rows
        .into_iter()
        .map(|r| {
            let cells = r.as_array().cloned().unwrap_or_default();
            Value::Object(columns.iter().cloned().zip(cells).collect::<Map<String, Value>>())
        })
        .collect();
    c.set_status(json!(format!("{} row(s)", out.len())));
    Ok(table_val(out))
});

/// Show the credential field of the selected authentication mode.
fn presto_refresh<'a>(_o: &'a BuiltinOptions, node: &'a mut FrontendNode, field: &'a str, value: &'a Value, _r: &'a RefreshContext) -> BoxFuture<'a, Result<(), ComponentError>> {
    Box::pin(async move {
        if field == "auth_mode" {
            let basic = value.as_str() == Some("basic");
            set_show(node, &["password"], basic);
            set_show(node, &["api_key"], !basic);
        }
        Ok(())
    })
}

/// Register `SQLDatabase` and `WatsonxDataPresto`.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, sqldatabase_template(), sqldatabase_run)).register(Def::new(o, presto_template(), presto_run).with_refresh(presto_refresh));
}

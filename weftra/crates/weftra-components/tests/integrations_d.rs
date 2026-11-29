//! Integration tests of slice (d): `MCPTools` over a real stdio child process (this test binary re-executed as the
//! MCP server) and the SQL component against a real SQLite database.
#![cfg(all(feature = "mcp", feature = "ext-d"))]

use std::sync::Arc;

use indexmap::IndexMap;
use nexura_core::{FnTool, ToolOutput, ToolSpec};
use weftra_components::mcp_tools::McpToolsComponent;
use weftra_components::{BuiltinOptions, InMemoryMcpServers, McpServerConfig};
use weftra_core::{Component, ComponentContext, FlowValue};
use nexura_mcp::{McpServer, ServerConfig};
use serde_json::json;

/// The fixture server: when this test binary is started with `NEXURA_MCP_FIXTURE=1` it serves one `echo` tool over
/// stdio until the client closes the pipe; in a normal test run it does nothing.
#[tokio::test(flavor = "multi_thread")]
async fn mcp_stdio_fixture_server() {
    if std::env::var("NEXURA_MCP_FIXTURE").as_deref() != Ok("1") {
        return;
    }
    // libtest's own `test ... ` progress line has no newline: end it so the first JSON frame starts on its own line
    println!();
    let server = McpServer::new(ServerConfig::new("fixture", "1.0"));
    server
        .add_tool(Arc::new(FnTool::new(
            ToolSpec::new("echo", "Echo the text back", json!({"type": "object", "properties": {"text": {"type": "string"}, "times": {"type": "integer"}}, "required": ["text"]})),
            |args, _ctx| async move {
                let text = args["text"].as_str().unwrap_or("").to_owned();
                let times = args.get("times").and_then(|t| t.as_i64()).unwrap_or(1).max(1) as usize;
                Ok(ToolOutput::text(text.repeat(times)))
            },
        )))
        .unwrap();
    server.serve_stdio().await.unwrap();
}

fn inputs(pairs: Vec<(&str, FlowValue)>) -> IndexMap<String, FlowValue> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

fn fixture_servers() -> Arc<InMemoryMcpServers> {
    let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let servers = Arc::new(InMemoryMcpServers::new());
    servers.insert(
        Some("u1"),
        McpServerConfig {
            name: "fixture".into(),
            transport: "stdio".into(),
            command: Some(exe),
            args: vec!["--exact".into(), "mcp_stdio_fixture_server".into(), "--nocapture".into(), "--test-threads=1".into()],
            env: [("NEXURA_MCP_FIXTURE".to_owned(), "1".to_owned())].into(),
            ..Default::default()
        },
    );
    servers
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_tools_over_stdio_lists_tools_and_response_calls_one() {
    let opts = BuiltinOptions::default().with_mcp_servers(fixture_servers());
    let comp = McpToolsComponent::new(opts).allow_any_stdio_command();

    // the Tool output: agent tools of the child's server
    let ctx = ComponentContext::standalone("MCPTools-1", inputs(vec![("mcp_server", FlowValue::Json(json!({"name": "fixture"}))), ("tool_prefix", FlowValue::Text("fx".into()))])).with_user_id("u1");
    let FlowValue::Tools(tools) = comp.run_output("tools", &ctx).await.unwrap() else { panic!("tools expected") };
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "fx_echo");
    let out = tools[0].call(json!({"text": "ab", "times": 2}), &Default::default()).await.unwrap();
    assert_eq!(out.content, "abab");

    // the response output: one tool called from the canvas, arguments typed from the schema
    let ctx = ComponentContext::standalone(
        "MCPTools-2",
        inputs(vec![("mcp_server", FlowValue::Text("fixture".into())), ("tool", FlowValue::Text("echo".into())), ("text", FlowValue::Text("xy".into())), ("times", FlowValue::Text("3".into()))]),
    )
    .with_user_id("u1");
    let FlowValue::Table(t) = comp.run_output("response", &ctx).await.unwrap() else { panic!("table expected") };
    assert_eq!(t.rows[0]["text"], "xyxyxy");
    assert_eq!(t.rows[0]["type"], "text");
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_is_refused_without_the_operator_opt_in() {
    // not resolved through the host: the flow JSON alone must not start processes
    let comp = McpToolsComponent::new(BuiltinOptions::default());
    let cfg = json!({"name": "x", "config": {"command": "python3", "args": ["-m", "x"]}});
    let ctx = ComponentContext::standalone("MCPTools-1", inputs(vec![("mcp_server", FlowValue::Json(cfg))]));
    let e = comp.run_output("tools", &ctx).await.unwrap_err().to_string();
    assert!(e.contains("stdio"), "{e}");
    // another user cannot reach a server of u1
    let comp = McpToolsComponent::new(BuiltinOptions::default().with_mcp_servers(fixture_servers())).allow_any_stdio_command();
    let ctx = ComponentContext::standalone("MCPTools-1", inputs(vec![("mcp_server", FlowValue::Text("fixture".into()))])).with_user_id("u2");
    assert!(comp.run_output("tools", &ctx).await.unwrap_err().to_string().contains("not configured"));
}

// ---------------------------------------------------------------------------------------------
// SQLComponent: SQLite for real, MySQL over the in-memory driver
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "sql")]
mod sql {
    use super::*;
    use nexura_connectors::connectors::sql::InMemorySqlDriver;
    use nexura_connectors::security::StaticResolver;
    use weftra_components::sql_query::SqlComponent;
    use weftra_core::value::Secret;
    use sqlx::{ConnectOptions, Connection, Executor};

    fn secret(s: &str) -> FlowValue {
        FlowValue::Secret(Secret::new(s))
    }

    async fn make_db(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("shop.db");
        let mut conn = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).create_if_missing(true).connect().await.unwrap();
        conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL, active BOOLEAN, img BLOB, note VARCHAR(10))").await.unwrap();
        conn.execute("INSERT INTO items VALUES (1, 'apple', 1.5, 1, x'0aff', NULL), (2, 'pear', 2.25, 0, NULL, 'ripe'), (3, 'plum', 3.0, 1, NULL, 'x')").await.unwrap();
        conn.close().await.unwrap();
        path
    }

    async fn run(opts: BuiltinOptions, url: &str, query: &str, extra: Vec<(&str, FlowValue)>) -> Result<FlowValue, weftra_core::ComponentError> {
        let mut pairs = vec![("database_url", secret(url)), ("query", FlowValue::Text(query.into()))];
        pairs.extend(extra);
        SqlComponent::new(opts).run_output("run_sql_query", &ComponentContext::standalone("SQLComponent-1", inputs(pairs))).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sqlite_files_are_read_for_real_inside_the_file_root() {
        let dir = tempfile::tempdir().unwrap();
        make_db(dir.path()).await;
        let opts = BuiltinOptions::default().with_file_root(dir.path());
        let FlowValue::Table(t) = run(opts.clone(), "sqlite:shop.db", "SELECT id, name, price, active, img, note FROM items WHERE price > 1.6 OR id = 1 ORDER BY id", vec![]).await.unwrap() else { panic!() };
        assert_eq!(t.columns, ["id", "name", "price", "active", "img", "note"]);
        assert_eq!(t.rows.len(), 3);
        assert_eq!(t.rows[0]["name"], "apple");
        assert_eq!(t.rows[0]["price"], 1.5);
        assert_eq!(t.rows[0]["active"], 1, "SQLite stores booleans as integers");
        assert_eq!(t.rows[0]["img"], "0x0aff");
        assert_eq!(t.rows[0]["note"], serde_json::Value::Null);
        assert_eq!(t.rows[1]["id"], 2);

        // the row cap applies; absolute paths inside the root work too
        let FlowValue::Table(t) = run(opts.clone(), "sqlite://shop.db", "SELECT name FROM items ORDER BY id", vec![("max_rows", FlowValue::Number(2.into()))]).await.unwrap() else { panic!() };
        assert_eq!(t.rows.len(), 2);
        let FlowValue::Table(t) = run(opts.clone(), &format!("sqlite://{}", dir.path().join("shop.db").display()), "SELECT id, name FROM items WHERE id > 100", vec![]).await.unwrap() else { panic!() };
        assert!(t.rows.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sqlite_refuses_writes_and_paths_outside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_db(dir.path()).await;
        let opts = BuiltinOptions::default().with_file_root(dir.path());
        for q in ["DELETE FROM items", "INSERT INTO items VALUES (9,'x',1,1,NULL,NULL)", "DROP TABLE items", "SELECT 1; SELECT 2", "PRAGMA writable_schema = ON", "ATTACH DATABASE 'other.db' AS o"] {
            assert!(run(opts.clone(), "sqlite:shop.db", q, vec![]).await.is_err(), "{q} must be refused");
        }
        // the data is untouched
        let FlowValue::Table(t) = run(opts.clone(), "sqlite:shop.db", "SELECT count(*) AS n FROM items", vec![]).await.unwrap() else { panic!() };
        assert_eq!(t.rows[0]["n"], 3);
        let e = run(opts.clone(), "sqlite:../shop.db", "SELECT 1", vec![]).await.unwrap_err().to_string();
        assert!(e.contains("outside") || e.contains("cannot access"), "{e}");
        let e = run(opts.clone(), "sqlite:///etc/passwd", "SELECT 1", vec![]).await.unwrap_err().to_string();
        assert!(e.contains("outside") || e.contains("cannot access"), "{e}");
        // without a file root only in-memory databases open
        let e = run(BuiltinOptions::default(), &format!("sqlite:{}", path.display()), "SELECT 1", vec![]).await.unwrap_err().to_string();
        assert!(e.contains("file root"), "{e}");
        let FlowValue::Table(t) = run(BuiltinOptions::default(), "sqlite::memory:", "SELECT 1 AS one", vec![]).await.unwrap() else { panic!() };
        assert_eq!(t.rows[0]["one"], 1);
    }

    #[tokio::test]
    async fn mysql_urls_use_the_mysql_connector_with_a_read_only_transaction() {
        let driver = InMemorySqlDriver { columns: vec!["id".into(), "name".into()], rows: vec![vec![json!(1), json!("ada")]], ..Default::default() };
        let log = driver.log.clone();
        let resolver = Arc::new(StaticResolver::new().with("db.example.test", &["93.184.216.34"]));
        let comp = SqlComponent::new(BuiltinOptions::default()).with_mysql_factory(Arc::new(driver)).with_resolver(resolver);
        for scheme in ["mysql", "mariadb"] {
            let url = format!("{scheme}://reader:Zq9pw7@db.example.test:3306/app");
            let ctx = ComponentContext::standalone("SQLComponent-1", inputs(vec![("database_url", secret(&url)), ("query", FlowValue::Text("SELECT id, name FROM users".into()))]));
            let FlowValue::Table(t) = comp.run_output("run_sql_query", &ctx).await.unwrap() else { panic!() };
            assert_eq!(t.rows[0]["name"], "ada");
        }
        {
            let l = log.lock();
            assert_eq!(l.reads.len(), 2);
            assert_eq!(l.reads[0].2, "START TRANSACTION READ ONLY");
            assert!(l.connects.iter().all(|(host, ip)| host == "db.example.test" && ip.to_string() == "93.184.216.34"));
        }
        // writes never reach the driver and the password never shows up in errors
        let ctx = ComponentContext::standalone("SQLComponent-1", inputs(vec![("database_url", secret("mysql://reader:Zq9pw7@db.example.test:3306/app")), ("query", FlowValue::Text("DELETE FROM users".into()))]));
        let e = comp.run_output("run_sql_query", &ctx).await.unwrap_err().to_string();
        assert!(!e.contains("Zq9pw7"), "{e}");
        assert_eq!(log.lock().writes.len(), 0);
        // unknown schemes are refused up front
        let ctx = ComponentContext::standalone("SQLComponent-1", inputs(vec![("database_url", secret("oracle://u:p@h/db")), ("query", FlowValue::Text("SELECT 1".into()))]));
        assert!(comp.run_output("run_sql_query", &ctx).await.unwrap_err().to_string().contains("must start with"));
    }
}

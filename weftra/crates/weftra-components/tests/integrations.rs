//! Component-level request assertions for the remote vector stores, provider presets, MCP tools, knowledge base and
//! SQL. Every call goes through `MockTransport` (or an in-memory SQL driver); nothing touches the network.
#![cfg(all(feature = "pinecone", feature = "weaviate", feature = "milvus", feature = "elastic", feature = "astra", feature = "azure", feature = "xai", feature = "nvidia", feature = "mcp", feature = "knowledge", feature = "sql"))]

use std::sync::Arc;

use indexmap::IndexMap;
use nexura_core::http::{Method, MockResponse, MockTransport};
use nexura_core::{EmbedPurpose, ExecutionContext};
use weftra_components::{builtin_registry, BuiltinOptions};
use weftra_core::value::{Secret, Table};
use weftra_core::{ComponentContext, ComponentRegistry, FlowValue};
use nexura_llm::ProviderOptions;
use serde_json::{json, Value};

fn secret(s: &str) -> FlowValue {
    FlowValue::Secret(Secret::new(s))
}

fn inputs(pairs: Vec<(&str, FlowValue)>) -> IndexMap<String, FlowValue> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

async fn run(reg: &ComponentRegistry, ty: &str, output: &str, inp: IndexMap<String, FlowValue>) -> Result<FlowValue, weftra_core::ComponentError> {
    let ctx = ComponentContext::standalone(&format!("{ty}-1"), inp);
    reg.get(ty).unwrap().run_output(output, &ctx).await
}

fn fake_embeddings(opts: &BuiltinOptions, dims: usize) -> FlowValue {
    FlowValue::Embeddings(opts.models.init_embedding_model("fake:e", &ProviderOptions::new().extra("dimensions", json!(dims))).unwrap())
}

/// The texts of a `search_results` list.
fn texts(v: &FlowValue) -> Vec<String> {
    let FlowValue::List(l) = v else { panic!("list of data expected, got {v:?}") };
    l.iter().map(|x| x.to_text().unwrap()).collect()
}

fn body(req: &nexura_core::http::HttpRequest) -> Value {
    req.json_body().unwrap_or_else(|| panic!("no json body on {}", req.url))
}

#[tokio::test]
async fn pinecone_search_resolves_the_host_and_queries_the_namespace() {
    let mock = MockTransport::new();
    mock.route_always(Method::Get, "/indexes/docs", MockResponse::json(200, json!({"name":"docs","dimension":2,"metric":"cosine","host":"idx.svc.pinecone.io","status":{"ready":true}})));
    mock.route_always(Method::Post, "/describe_index_stats", MockResponse::json(200, json!({"dimension":2,"namespaces":{"ns":{"vectorCount":2}},"totalVectorCount":2})));
    mock.route_always(Method::Get, "/namespaces/ns", MockResponse::json(200, json!({"name":"ns","record_count":2})));
    let vid = |id: &str| nexura_pinecone::vector_id(id);
    mock.route_always(
        Method::Post,
        "/query",
        MockResponse::json(
            200,
            json!({"matches":[
                {"id": vid("a"), "score": 0.9, "metadata": {"nexura_id":"a","nexura_text":"t-a","nexura_meta":"{}"}},
                {"id": vid("b"), "score": 0.4, "metadata": {"nexura_id":"b","nexura_text":"t-b","nexura_meta":"{}"}}
            ],"namespace":"ns"}),
        ),
    );
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let emb = fake_embeddings(&opts, 2);
    let reg = builtin_registry(opts);
    let v = run(
        &reg,
        "Pinecone",
        "search_results",
        inputs(vec![
            ("index_name", "docs".into()),
            ("namespace", "ns".into()),
            ("pinecone_api_key", secret("pc-secret")),
            ("embedding", emb),
            ("search_query", "hello".into()),
            ("number_of_results", FlowValue::Number(3.into())),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(texts(&v), ["t-a", "t-b"]);
    let control = mock.requests().into_iter().find(|r| r.url.contains("/indexes/docs")).expect("control plane lookup");
    assert_eq!(control.method, Method::Get);
    assert_eq!(control.header_value("api-key"), Some("pc-secret"));
    let q = mock.requests().into_iter().rfind(|r| r.url == "https://idx.svc.pinecone.io/query").expect("query request");
    assert_eq!(q.header_value("api-key"), Some("pc-secret"));
    let b = body(&q);
    assert_eq!(b["namespace"], "ns");
    assert_eq!(b["topK"], 3);
    assert_eq!(b["includeMetadata"], true);
    assert_eq!(b["vector"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn weaviate_search_sends_a_near_vector_graphql_query_with_the_class() {
    let mock = MockTransport::new();
    let class = json!({"class":"Docs","description":"nexura dims=2","vectorIndexConfig":{"distance":"cosine"},"properties":[{"name":"nx_id"},{"name":"nx_text"},{"name":"nx_meta"}]});
    mock.route_always(Method::Get, "/v1/schema", MockResponse::json(200, class));
    let obj = |id: &str, d: f64| json!({"nx_id": id, "nx_text": format!("t-{id}"), "nx_meta": "{}", "_additional": {"id": nexura_weaviate::object_id(id), "distance": d}});
    mock.route_always(Method::Post, "/v1/graphql", MockResponse::json(200, json!({"data":{"Get":{"Docs":[obj("a", 0.1), obj("b", 0.6)]}}})));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let emb = fake_embeddings(&opts, 2);
    let reg = builtin_registry(opts);
    let v = run(
        &reg,
        "Weaviate",
        "search_results",
        inputs(vec![
            ("url", "http://weaviate.example:8080".into()),
            ("api_key", secret("wv-key")),
            ("index_name", "docs".into()),
            ("embedding", emb),
            ("search_query", "hello".into()),
            ("number_of_results", FlowValue::Number(2.into())),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(texts(&v), ["t-a", "t-b"]);
    let q = mock.requests().into_iter().rfind(|r| r.url == "http://weaviate.example:8080/v1/graphql").expect("graphql request");
    assert_eq!(q.method, Method::Post);
    assert_eq!(q.header_value("authorization"), Some("Bearer wv-key"));
    let query = body(&q)["query"].as_str().unwrap().to_owned();
    assert!(query.contains("Docs("), "{query}");
    assert!(query.contains("nearVector"), "{query}");
    assert!(query.contains("limit:2"), "{query}");
}

#[tokio::test]
async fn milvus_search_posts_the_ann_request_with_the_token() {
    let mock = MockTransport::new();
    let described = json!({"code": 0, "data": {"collectionName": "c", "fields": [
        {"name": "id", "type": "VarChar", "primaryKey": true},
        {"name": "vector", "type": "FloatVector", "params": [{"key": "dim", "value": "2"}]}],
        "indexes": [{"fieldName": "vector", "indexName": "vector_idx", "metricType": "COSINE"}]}});
    mock.route_always(Method::Post, "/v2/vectordb/collections/describe", MockResponse::json(200, described));
    mock.route_always(Method::Post, "/v2/vectordb/collections/has", MockResponse::json(200, json!({"code": 0, "data": {"has": true}})));
    mock.route_always(
        Method::Post,
        "/v2/vectordb/entities/search",
        MockResponse::json(200, json!({"code": 0, "data": [{"id": "a", "distance": 0.9, "text": "t-a", "metadata": {}}, {"id": "b", "distance": 0.2, "text": "t-b", "metadata": {}}]})),
    );
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let emb = fake_embeddings(&opts, 2);
    let reg = builtin_registry(opts);
    let v = run(
        &reg,
        "Milvus",
        "search_results",
        inputs(vec![
            ("uri", "http://milvus.example:19530".into()),
            ("password", secret("root:Milvus")),
            ("collection_name", "c".into()),
            ("embedding", emb),
            ("search_query", "hello".into()),
            ("number_of_results", FlowValue::Number(2.into())),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(texts(&v), ["t-a", "t-b"]);
    let q = mock.requests().into_iter().rfind(|r| r.url == "http://milvus.example:19530/v2/vectordb/entities/search").expect("search request");
    assert_eq!(q.header_value("authorization"), Some("Bearer root:Milvus"));
    let b = body(&q);
    assert_eq!(b["collectionName"], "c");
    assert_eq!(b["dbName"], "default");
    assert_eq!(b["annsField"], "vector");
    assert_eq!(b["data"].as_array().unwrap().len(), 1);
    assert_eq!(b["limit"], 2);
}

#[tokio::test]
async fn elasticsearch_knn_search_uses_basic_auth_and_the_index_name() {
    let mock = MockTransport::new();
    mock.route_always(Method::Head, "/docs", MockResponse::text(200, ""));
    mock.route_always(Method::Get, "/docs/_mapping", MockResponse::json(200, json!({"docs": {"mappings": {"properties": {"vector": {"type": "dense_vector", "dims": 2, "similarity": "cosine"}}}}})));
    let hit = |id: &str, score: f64| json!({"_id": id, "_score": score, "_source": {"text": format!("t-{id}"), "metadata": {"k": 1}}});
    mock.route_always(Method::Post, "/docs/_search", MockResponse::json(200, json!({"hits": {"hits": [hit("a", 0.95), hit("b", 0.7)]}})));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let emb = fake_embeddings(&opts, 2);
    let reg = builtin_registry(opts);
    let v = run(
        &reg,
        "Elasticsearch",
        "search_results",
        inputs(vec![
            ("elasticsearch_url", "http://es.example:9200".into()),
            ("index_name", "docs".into()),
            ("username", "elastic".into()),
            ("password", secret("es-pass")),
            ("embedding", emb),
            ("search_query", "hello".into()),
            ("number_of_results", FlowValue::Number(3.into())),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(texts(&v), ["t-a", "t-b"]);
    let q = mock.requests().into_iter().rfind(|r| r.url == "http://es.example:9200/docs/_search").expect("search request");
    assert!(q.header_value("authorization").unwrap().starts_with("Basic "));
    let knn = &body(&q)["knn"];
    assert_eq!(knn["field"], "vector");
    assert_eq!(knn["k"], 3);
    assert_eq!(knn["query_vector"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn opensearch_knn_search_wraps_the_vector_in_the_query_clause() {
    let mock = MockTransport::new();
    mock.route_always(Method::Head, "/docs", MockResponse::text(200, ""));
    mock.route_always(Method::Get, "/docs/_mapping", MockResponse::json(200, json!({"docs": {"mappings": {"properties": {"vector": {"type": "knn_vector", "dimension": 2, "method": {"name": "hnsw", "space_type": "l2"}}}}}})));
    mock.route_always(Method::Post, "/docs/_search", MockResponse::json(200, json!({"hits": {"hits": [{"_id": "a", "_score": 0.5, "_source": {"text": "t-a", "metadata": {}}}]}})));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let emb = fake_embeddings(&opts, 2);
    let reg = builtin_registry(opts);
    let v = run(
        &reg,
        "OpenSearchVectorStoreComponent",
        "search_results",
        inputs(vec![
            ("opensearch_url", "https://os.example:9200".into()),
            ("index_name", "docs".into()),
            ("space_type", "l2".into()),
            ("password", secret("os-pass")),
            ("embedding", emb),
            ("search_query", "hello".into()),
            ("number_of_results", FlowValue::Number(4.into())),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(texts(&v), ["t-a"]);
    let q = mock.requests().into_iter().rfind(|r| r.url == "https://os.example:9200/docs/_search").expect("search request");
    let b = body(&q);
    assert_eq!(b["size"], 4);
    assert_eq!(b["query"]["knn"]["vector"]["k"], 4);
    assert_eq!(b["query"]["knn"]["vector"]["vector"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn astra_find_uses_vector_sort_on_the_keyspace_collection() {
    let mock = MockTransport::new();
    // the more specific collection route must come first: the keyspace route also matches collection URLs
    let hit = |id: &str, sim: f64| json!({"_id": id, "text": format!("t-{id}"), "metadata": {"k": 1}, "$similarity": sim});
    mock.route_always(Method::Post, "/default_keyspace/docs", MockResponse::json(200, json!({"data": {"documents": [hit("a", 0.95), hit("b", 0.7)], "nextPageState": null}})));
    mock.route_always(Method::Post, "/default_keyspace", MockResponse::json(200, json!({"status": {"collections": [{"name": "docs", "options": {"vector": {"dimension": 2, "metric": "cosine"}}}]}})));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let emb = fake_embeddings(&opts, 2);
    let reg = builtin_registry(opts);
    let v = run(
        &reg,
        "AstraDB",
        "search_results",
        inputs(vec![
            ("api_endpoint", "https://astra.example.test".into()),
            ("token", secret("AstraCS:secret")),
            ("collection_name", "docs".into()),
            ("embedding_model", emb),
            ("search_query", "hello".into()),
            ("number_of_results", FlowValue::Number(2.into())),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(texts(&v), ["t-a", "t-b"]);
    let q = mock.requests().into_iter().rfind(|r| r.url == "https://astra.example.test/api/json/v1/default_keyspace/docs").expect("find request");
    assert_eq!(q.header_value("token"), Some("AstraCS:secret"));
    let find = &body(&q)["find"];
    assert_eq!(find["sort"]["$vector"].as_array().unwrap().len(), 2);
    assert_eq!(find["options"]["limit"], 2);
    assert_eq!(find["options"]["includeSimilarity"], true);
}

#[tokio::test]
async fn azure_chat_targets_the_deployment_with_the_api_key_header() {
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"id":"c1","model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hi from azure"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":3,"total_tokens":6}})));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let v = run(
        &reg,
        "AzureOpenAIModel",
        "text_output",
        inputs(vec![
            ("azure_endpoint", "https://res.openai.azure.com".into()),
            ("azure_deployment", "gpt-4o-deploy".into()),
            ("api_key", secret("az-key")),
            ("api_version", "2024-10-21".into()),
            ("temperature", FlowValue::Number(serde_json::Number::from_f64(0.2).unwrap())),
            ("max_tokens", FlowValue::Number(64.into())),
            ("input_value", "hello".into()),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(v.to_text().unwrap(), "hi from azure");
    let r = &mock.requests()[0];
    assert_eq!(r.method, Method::Post);
    assert_eq!(r.url, "https://res.openai.azure.com/openai/deployments/gpt-4o-deploy/chat/completions?api-version=2024-10-21");
    assert_eq!(r.header_value("api-key"), Some("az-key"));
    assert_eq!(r.header_value("authorization"), None);
    let b = body(r);
    assert_eq!(b["messages"], json!([{"role":"user","content":"hello"}]));
    assert!((b["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
    // Azure takes `max_completion_tokens` (see nexura_openai::MaxTokensField::Auto)
    assert_eq!(b["max_completion_tokens"], 64);
}

#[tokio::test]
async fn xai_chat_posts_to_the_xai_base_with_a_bearer_key() {
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"id":"x1","model":"grok-2-latest","choices":[{"index":0,"message":{"role":"assistant","content":"hi from grok"},"finish_reason":"stop"}]})));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let v = run(
        &reg,
        "xAIModel",
        "text_output",
        inputs(vec![
            ("api_key", secret("xai-key")),
            ("model_name", "grok-2-latest".into()),
            ("seed", FlowValue::Number(7.into())),
            ("max_tokens", FlowValue::Number(32.into())),
            ("input_value", "hello".into()),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(v.to_text().unwrap(), "hi from grok");
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://api.x.ai/v1/chat/completions");
    assert_eq!(r.header_value("authorization"), Some("Bearer xai-key"));
    let b = body(r);
    assert_eq!(b["model"], "grok-2-latest");
    assert_eq!(b["seed"], 7);
    assert_eq!(b["max_tokens"], 32);
}

#[tokio::test]
async fn nvidia_embeddings_send_query_and_passage_input_types_by_purpose() {
    let mock = MockTransport::new();
    let vectors = json!({"object":"list","model":"nvidia/nv-embed-v1","data":[{"object":"embedding","index":0,"embedding":[0.1,0.2]}],"usage":{"prompt_tokens":1,"total_tokens":1}});
    mock.push(MockResponse::json(200, vectors.clone()));
    mock.push(MockResponse::json(200, vectors));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let v = run(&reg, "NVIDIAEmbeddingsComponent", "embeddings", inputs(vec![("model", "nvidia/nv-embed-v1".into()), ("nvidia_api_key", secret("nv-key"))])).await.unwrap();
    let FlowValue::Embeddings(e) = v else { panic!("embeddings handle expected") };
    let ctx = ExecutionContext::new();
    e.embed(&["what is rust".to_owned()], EmbedPurpose::Query, &ctx).await.unwrap();
    e.embed(&["Rust is a language".to_owned()], EmbedPurpose::Document, &ctx).await.unwrap();
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    for r in &reqs {
        assert_eq!(r.url, "https://integrate.api.nvidia.com/v1/embeddings");
        assert_eq!(r.header_value("authorization"), Some("Bearer nv-key"));
    }
    assert_eq!(body(&reqs[0])["input_type"], "query");
    assert_eq!(body(&reqs[1])["input_type"], "passage");
}

#[tokio::test]
async fn mcp_tools_connects_over_streamable_http_and_calls_the_tool() {
    let mock = MockTransport::new();
    let rpc = |id: i64, result: Value| MockResponse::json(200, json!({"jsonrpc":"2.0","id":id,"result":result}));
    mock.push(MockResponse::text(404, "not found")) // server/discover: a legacy server
        .push(rpc(2, json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"docs","version":"1"}})).with_header("Mcp-Session-Id", "s-1"))
        .push(MockResponse::text(202, ""))
        .push(rpc(3, json!({"tools":[{"name":"search_docs","description":"Search the docs","inputSchema":{"type":"object"}}]})))
        // the tool is called after the component's toolset has been dropped: its own client keeps the session alive
        .push(rpc(4, json!({"content":[{"type":"text","text":"pong"}]})));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    // a blank `headers` value (an unset dict input) means no extra headers
    let v = run(
        &reg,
        "MCPTools",
        "tools",
        inputs(vec![
            ("mcp_server", "https://mcp.example.test/mcp".into()),
            ("api_key", secret("mcp-token")),
            ("headers", FlowValue::Text(String::new())),
            ("tool_prefix", "docs".into()),
        ]),
    )
    .await
    .unwrap();
    let FlowValue::Tools(tools) = v else { panic!("tool list expected") };
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].spec().name, "docs_search_docs");
    let out = tools[0].call(json!({"query": "rust"}), &nexura_core::ToolContext::default()).await.unwrap();
    assert_eq!(out.content, "pong");
    let reqs = mock.requests();
    for r in &reqs {
        assert_eq!(r.url, "https://mcp.example.test/mcp");
        assert_eq!(r.header_value("authorization"), Some("Bearer mcp-token"));
    }
    let call = reqs.last().unwrap();
    assert_eq!(call.header_value("mcp-session-id"), Some("s-1"));
    let b = call.json_body().unwrap();
    assert_eq!(b["method"], "tools/call");
    assert_eq!(b["params"]["name"], "search_docs");
    assert_eq!(b["params"]["arguments"], json!({"query": "rust"}));
}

#[tokio::test]
async fn mcp_tools_rejects_malformed_headers_without_a_request() {
    let mock = MockTransport::new();
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let err = run(&reg, "MCPTools", "tools", inputs(vec![("mcp_server", "https://mcp.example.test/mcp".into()), ("headers", FlowValue::Text("not json".into()))])).await.unwrap_err().to_string();
    assert!(err.contains("Headers must be"), "{err}");
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn vertex_credentials_are_never_echoed_in_errors() {
    let dir = tempfile::tempdir().unwrap();
    let mock = MockTransport::new();
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()).with_file_root(dir.path()));
    // a pasted key (not JSON, not a file under the root) must not come back in the error
    let pasted = "-----BEGIN PRIVATE KEY-----SECRET-MARK-7731-----END PRIVATE KEY-----";
    let err = run(&reg, "VertexAiModel", "text_output", inputs(vec![("credentials", secret(pasted)), ("input_value", "hi".into())])).await.unwrap_err().to_string();
    assert!(err.contains("Credentials must be"), "{err}");
    assert!(!err.contains("SECRET-MARK"), "{err}");
    let err = run(&reg, "VertexAiModel", "text_output", inputs(vec![("credentials", secret("{\"type\":\"service_account\",\"private_key\":\"SECRET-MARK-7731\"}")), ("input_value", "hi".into())])).await.unwrap_err().to_string();
    assert!(!err.contains("SECRET-MARK"), "{err}");
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn elasticsearch_rejects_a_cloud_id_secret_before_any_request() {
    let mock = MockTransport::new();
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let emb = fake_embeddings(&opts, 2);
    let reg = builtin_registry(opts);
    let err = run(
        &reg,
        "Elasticsearch",
        "search_results",
        inputs(vec![("cloud_id", secret("deployment:Zm9v")), ("embedding", emb), ("search_query", "hello".into())]),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("Cloud ID is not supported"), "{err}");
    assert!(!err.contains("Zm9v"), "{err}");
    assert!(mock.requests().is_empty());
}

/// Resolves every host to one address and counts the lookups (no real DNS).
struct FixedResolver {
    ip: std::net::IpAddr,
    lookups: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl nexura_connectors::security::Resolver for FixedResolver {
    async fn resolve(&self, _host: &str, _port: u16) -> Vec<std::net::IpAddr> {
        self.lookups.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        vec![self.ip]
    }
}

fn loopback_resolver() -> (Arc<FixedResolver>, Arc<std::sync::atomic::AtomicUsize>) {
    let lookups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    (Arc::new(FixedResolver { ip: "127.0.0.1".parse().unwrap(), lookups: lookups.clone() }), lookups)
}

#[tokio::test]
async fn sql_component_refuses_writes_before_any_connection() {
    use nexura_connectors::connectors::sql::InMemorySqlDriver;
    let driver = InMemorySqlDriver::default();
    let log = driver.log.clone();
    let opts = BuiltinOptions::default().allow_private_hosts(true);
    let (resolver, lookups) = loopback_resolver();
    let comp = weftra_components::sql_query::SqlComponent::with_factory(opts, Arc::new(driver)).with_resolver(resolver);
    let ctx = ComponentContext::standalone(
        "SQLComponent-1",
        inputs(vec![("database_url", secret("postgres://reader:pw@db.test:5432/app")), ("query", "DELETE FROM users".into())]),
    );
    use weftra_core::Component;
    let err = comp.run_output("run_sql_query", &ctx).await.unwrap_err().to_string();
    assert!(!err.contains("pw"), "the DSN password must not leak: {err}");
    assert_eq!(lookups.load(std::sync::atomic::Ordering::SeqCst), 0, "a rejected statement must not resolve the host");
    let l = log.lock();
    assert!(l.connects.is_empty() && l.reads.is_empty() && l.writes.is_empty(), "a rejected statement must not reach the database");
}

#[tokio::test]
async fn sql_component_reads_rows_through_the_read_only_query_path() {
    use nexura_connectors::connectors::sql::InMemorySqlDriver;
    let driver = InMemorySqlDriver { columns: vec!["id".into(), "name".into()], rows: vec![vec![json!(1), json!("ada")], vec![json!(2), json!("grace")]], ..Default::default() };
    let log = driver.log.clone();
    let opts = BuiltinOptions::default().allow_private_hosts(true);
    let (resolver, _) = loopback_resolver();
    let comp = weftra_components::sql_query::SqlComponent::with_factory(opts, Arc::new(driver)).with_resolver(resolver);
    let ctx = ComponentContext::standalone(
        "SQLComponent-1",
        inputs(vec![("database_url", secret("postgres://reader:pw@db.test:5432/app")), ("query", "SELECT id, name FROM users".into()), ("max_rows", FlowValue::Number(10.into()))]),
    );
    use weftra_core::Component;
    let FlowValue::Table(t) = comp.run_output("run_sql_query", &ctx).await.unwrap() else { panic!("table expected") };
    assert_eq!(t.rows.len(), 2);
    assert_eq!(t.rows[1]["name"], "grace");
    let l = log.lock();
    assert_eq!(l.reads.len(), 1);
    assert_eq!(l.reads[0].0, "SELECT id, name FROM users");
    assert_eq!(l.reads[0].2, "BEGIN READ ONLY");
}

#[tokio::test]
async fn sql_component_blocks_private_hosts_by_default() {
    use nexura_connectors::connectors::sql::InMemorySqlDriver;
    let driver = InMemorySqlDriver::default();
    let log = driver.log.clone();
    let (resolver, _) = loopback_resolver();
    let comp = weftra_components::sql_query::SqlComponent::with_factory(BuiltinOptions::default(), Arc::new(driver)).with_resolver(resolver);
    let ctx = ComponentContext::standalone("SQLComponent-1", inputs(vec![("database_url", secret("postgres://reader:pw@db.test:5432/app")), ("query", "SELECT 1".into())]));
    use weftra_core::Component;
    let err = comp.run_output("run_sql_query", &ctx).await.unwrap_err().to_string();
    assert!(err.contains("private or loopback"), "{err}");
    assert!(log.lock().connects.is_empty());
}

#[tokio::test]
async fn sql_component_does_not_echo_a_malformed_dsn() {
    use nexura_connectors::connectors::sql::InMemorySqlDriver;
    let driver = InMemorySqlDriver::default();
    let log = driver.log.clone();
    let opts = BuiltinOptions::default().allow_private_hosts(true);
    let comp = weftra_components::sql_query::SqlComponent::with_factory(opts, Arc::new(driver));
    let ctx = ComponentContext::standalone("SQLComponent-1", inputs(vec![("database_url", secret("postgres://reader:Zq9pw7@[::1,::2/app")), ("query", "SELECT 1".into())]));
    use weftra_core::Component;
    let err = comp.run_output("run_sql_query", &ctx).await.unwrap_err().to_string();
    assert!(!err.contains("Zq9pw7"), "{err}");
    assert!(log.lock().connects.is_empty());
}

#[tokio::test]
async fn sql_component_block_message_does_not_echo_the_password() {
    use nexura_connectors::connectors::sql::InMemorySqlDriver;
    let driver = InMemorySqlDriver::default();
    let (resolver, _) = loopback_resolver();
    let comp = weftra_components::sql_query::SqlComponent::with_factory(BuiltinOptions::default(), Arc::new(driver)).with_resolver(resolver);
    let ctx = ComponentContext::standalone("SQLComponent-1", inputs(vec![("database_url", secret("postgres://reader:Zq9pw7@db.test:5432/app")), ("query", "SELECT 1".into())]));
    use weftra_core::Component;
    let err = comp.run_output("run_sql_query", &ctx).await.unwrap_err().to_string();
    assert!(err.contains("private or loopback"), "{err}");
    assert!(!err.contains("Zq9pw7"), "{err}");
}

#[tokio::test]
async fn knowledge_base_component_searches_the_host_knowledge_base() {
    use nexura_knowledge::{InMemoryFullTextIndex, IngestRequest, KnowledgeBase};
    let opts = BuiltinOptions::default();
    let embedder = opts.models.init_embedding_model("fake:kb", &ProviderOptions::new().extra("dimensions", json!(16))).unwrap();
    let kb = Arc::new(KnowledgeBase::new(Arc::new(nexura_vectorstores::InMemoryVectorStore::new()), embedder, Arc::new(InMemoryFullTextIndex::new())));
    let ctx = ExecutionContext::new();
    kb.ingest(IngestRequest::new("default", "handbook", "leave.md", "Employees receive twenty days of paid leave each year."), &ctx).await.unwrap();
    kb.ingest(IngestRequest::new("default", "handbook", "travel.md", "Travel expenses need a receipt within thirty days."), &ctx).await.unwrap();
    let reg = builtin_registry(opts.with_knowledge_base(kb));
    let v = run(&reg, "KnowledgeBase", "retrieve_data", inputs(vec![("collection_id", "handbook".into()), ("search_query", "paid leave".into()), ("top_k", FlowValue::Number(2.into()))])).await.unwrap();
    let FlowValue::Table(Table { rows, .. }) = v else { panic!("table expected") };
    assert!(!rows.is_empty());
    assert!(rows.iter().any(|r| r["title"] == "leave.md"), "{rows:?}");
    assert!(rows[0].contains_key("chunk_id"));
    // the same knowledge base as an agent tool
    let FlowValue::Tools(tools) = run(&reg, "KnowledgeBase", "tool", inputs(vec![("collection_id", "handbook".into())])).await.unwrap() else { panic!("tool list expected") };
    assert_eq!(tools[0].spec().name, "search_knowledge");
}

#[tokio::test]
async fn knowledge_base_component_fails_without_a_host_knowledge_base() {
    let reg = builtin_registry(BuiltinOptions::default());
    let err = run(&reg, "KnowledgeBase", "retrieve_data", inputs(vec![("collection_id", "handbook".into()), ("search_query", "x".into())])).await.unwrap_err().to_string();
    assert!(err.contains("No knowledge base"), "{err}");
}

#[tokio::test]
async fn vertex_model_requires_credentials_before_any_request() {
    let mock = MockTransport::new();
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let err = run(&reg, "VertexAiModel", "text_output", inputs(vec![("input_value", "hi".into())])).await.unwrap_err().to_string();
    assert!(err.contains("Credentials"), "{err}");
    assert!(mock.requests().is_empty());
}

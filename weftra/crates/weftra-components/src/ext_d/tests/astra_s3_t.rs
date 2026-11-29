use super::*;

const EP: &str = "https://0123abcd-aaaa-bbbb-cccc-1234567890ab-us-east-2.apps.astra.datastax.com";

fn astra(extra: Vec<(&str, FlowValue)>) -> indexmap::IndexMap<String, FlowValue> {
    let mut v = vec![("token", secret("AstraCS:tok")), ("api_endpoint", t(EP)), ("collection_name", t("docs")), ("keyspace", t("ks"))];
    v.extend(extra);
    inp(v)
}

fn cmd(r: &HttpRequest) -> (String, Value) {
    let b = body(r);
    let (k, v) = b.as_object().unwrap().iter().next().unwrap();
    (k.clone(), v.clone())
}

#[tokio::test]
async fn data_api_find_pages_and_maps_outputs() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"data": {"documents": [{"_id": "1", "a": 1}], "nextPageState": "PS"}})));
    m.push(json_ok(json!({"data": {"documents": [{"_id": "2", "a": 2}], "nextPageState": null}})));
    let d = list_data(
        run(&m, "AstraDBDataAPI", "data", astra(vec![("operation", t("Find")), ("filter_query", FlowValue::Json(json!({"a": {"$gte": 1}}))), ("limit", t("5")), ("sort", FlowValue::Json(json!({"$vectorize": "cats"}))), ("include_similarity", t("true"))])).await.unwrap(),
    );
    assert_eq!(d.len(), 2);
    let r = get(&m, 0);
    assert_eq!((r.method, r.url.as_str()), (M::Post, "https://0123abcd-aaaa-bbbb-cccc-1234567890ab-us-east-2.apps.astra.datastax.com/api/json/v1/ks/docs"));
    assert_eq!(r.header_value("token"), Some("AstraCS:tok"));
    let (name, b) = cmd(&r);
    assert_eq!(name, "find");
    assert_eq!(b, json!({"filter": {"a": {"$gte": 1}}, "sort": {"$vectorize": "cats"}, "options": {"includeSimilarity": true, "limit": 5}}));
    assert_eq!(cmd(&get(&m, 1)).1["options"]["pageState"], "PS");

    let m = MockTransport::new();
    m.push(json_ok(json!({"data": {"documents": [{"x": 1}]}})));
    let tb = table(run(&m, "AstraDBDataAPI", "dataframe", astra(vec![])).await.unwrap());
    assert_eq!(tb.rows[0]["x"], 1);
    let m = MockTransport::new();
    m.push(json_ok(json!({"data": {"documents": [{"x": 1}]}})));
    let raw = data(run(&m, "AstraDBDataAPI", "raw", astra(vec![])).await.unwrap());
    assert_eq!(raw.data["count"], 1);
}

#[tokio::test]
async fn data_api_writes_counts_and_errors() {
    let m = MockTransport::new();
    m.push(json_ok(json!({"status": {"insertedIds": ["a1"]}})));
    m.push(json_ok(json!({"status": {"insertedIds": ["b1", "b2"]}})));
    m.push(json_ok(json!({"status": {"matchedCount": 2, "modifiedCount": 1}})));
    m.push(json_ok(json!({"status": {"deletedCount": 20, "moreData": true}})));
    m.push(json_ok(json!({"status": {"deletedCount": 3}})));
    m.push(json_ok(json!({"status": {"count": 7}})));
    let one = list_data(run(&m, "AstraDBDataAPI", "data", astra(vec![("operation", t("Insert One")), ("document", FlowValue::Json(json!({"name": "Ada"})))])).await.unwrap());
    assert_eq!(one[0].data["inserted_id"], "a1");
    assert_eq!(cmd(&get(&m, 0)), ("insertOne".into(), json!({"document": {"name": "Ada"}})));
    let many = list_data(run(&m, "AstraDBDataAPI", "data", astra(vec![("operation", t("Insert Many")), ("documents", FlowValue::Json(json!([{"n": 1}, {"n": 2}]))), ("ordered", t("true"))])).await.unwrap());
    assert_eq!(many[0].data["inserted_count"], 2);
    assert_eq!(cmd(&get(&m, 1)), ("insertMany".into(), json!({"documents": [{"n": 1}, {"n": 2}], "options": {"ordered": true}})));
    let up = list_data(run(&m, "AstraDBDataAPI", "data", astra(vec![("operation", t("Update Many")), ("filter_query", FlowValue::Json(json!({"s": "a"}))), ("update", FlowValue::Json(json!({"$set": {"s": "b"}}))), ("upsert", t("true"))])).await.unwrap());
    assert_eq!((up[0].data["matched_count"].clone(), up[0].data["modified_count"].clone()), (json!(2), json!(1)));
    assert_eq!(cmd(&get(&m, 2)), ("updateMany".into(), json!({"filter": {"s": "a"}, "update": {"$set": {"s": "b"}}, "options": {"upsert": true}})));
    let del = list_data(run(&m, "AstraDBDataAPI", "data", astra(vec![("operation", t("Delete Many")), ("filter_query", FlowValue::Json(json!({"s": "b"})))])).await.unwrap());
    assert_eq!(del[0].data["deleted_count"], 23);
    assert_eq!(m.requests().len(), 5);
    let cnt = list_data(run(&m, "AstraDBDataAPI", "data", astra(vec![("operation", t("Count Documents"))])).await.unwrap());
    assert_eq!(cmd(&get(&m, 5)), ("countDocuments".into(), json!({"filter": {}})));
    assert_eq!(cnt[0].data["count"], 7);

    // validation and error handling never touch the network or leak the token
    let m = MockTransport::new();
    let e = run(&m, "AstraDBDataAPI", "data", astra(vec![("operation", t("Delete One"))])).await.unwrap_err().to_string();
    assert!(e.contains("'filter_query' is required"));
    let e = run(&m, "AstraDBDataAPI", "data", inp(vec![("token", secret("t")), ("collection_name", t("docs"))])).await.unwrap_err().to_string();
    assert!(e.contains("API Endpoint"));
    let e = run(&m, "AstraDBDataAPI", "data", inp(vec![("token", secret("t")), ("collection_name", t("docs")), ("api_endpoint", t("https://127.0.0.1"))])).await.unwrap_err().to_string();
    assert!(e.contains("blocked"));
    let e = run(&m, "AstraDBDataAPI", "data", astra(vec![("collection_name", t("a/b"))])).await.unwrap_err().to_string();
    assert!(e.contains("collection name"));
    assert!(m.requests().is_empty());
    m.push(json_ok(json!({"errors": [{"message": "bad filter AstraCS:tok"}]})));
    let e = run(&m, "AstraDBDataAPI", "data", astra(vec![])).await.unwrap_err().to_string();
    assert!(e.contains("bad filter") && !e.contains("AstraCS:tok"), "{e}");
}

#[tokio::test]
async fn astradb_tool_builds_filters_and_vectorize_sort() {
    let params = FlowValue::Json(json!([
        {"name": "category", "attribute_name": "", "description": "Category", "metadata": "True", "mandatory": "True", "is_timestamp": "False", "operator": "$eq"},
        {"name": "tags", "attribute_name": "tag_list", "description": "Tags", "metadata": "False", "mandatory": "False", "is_timestamp": "False", "operator": "$in"},
        {"name": "since", "attribute_name": "created", "description": "Created after", "metadata": "False", "mandatory": "False", "is_timestamp": "True", "operator": "$gte"}
    ]));
    let ins = |extra: Vec<(&str, FlowValue)>| {
        let mut v = vec![("tool_name", t("search_docs")), ("tool_description", t("Search")), ("tools_params_v2", params.clone()), ("static_filters", FlowValue::Json(json!({"tenant": "acme"}))), ("number_of_results", t("3")), ("projection_attributes", t("title,!secret")), ("use_search_query", t("true")), ("use_vectorize", t("true"))];
        v.extend(extra);
        astra(v)
    };
    let m = MockTransport::new();
    m.push(json_ok(json!({"data": {"documents": [{"title": "T"}]}})));
    let FlowValue::Tools(tools) = run(&m, "AstraDBTool", "api_build_tool", ins(vec![])).await.unwrap() else { panic!() };
    assert_eq!(tools[0].name(), "search_docs");
    let schema = tools[0].spec().parameters;
    assert_eq!(schema["required"], json!(["category", "search_query"]));
    let o = tools[0].call(json!({"category": "news", "tags": "a,b", "since": "2024-03-21", "search_query": "ai news"}), &Default::default()).await.unwrap();
    assert!(o.content.contains("title"), "{}", o.content);
    let (name, b) = cmd(&get(&m, 0));
    assert_eq!(name, "find");
    assert_eq!(b["filter"], json!({"tenant": "acme", "metadata.category": {"$eq": "news"}, "tag_list": {"$in": ["a", "b"]}, "created": {"$gte": {"$date": 1710979200000i64}}}));
    assert_eq!(b["sort"], json!({"$vectorize": "ai news"}));
    assert_eq!(b["options"], json!({"limit": 3}));
    assert_eq!(b["projection"], json!({"$vector": false, "title": true, "secret": false}));
    // semantic search without vectorize needs an embedding model, which this component does not take
    let e = run(&m, "AstraDBTool", "api_run_model", ins(vec![("use_vectorize", t("false")), ("search_query", t("q"))])).await.unwrap_err().to_string();
    assert!(e.contains("Embedding model is not set"));
    let e = run(&m, "AstraDBTool", "api_run_model", ins(vec![("category", t("x")), ("since", t("last tuesday"))])).await.unwrap_err().to_string();
    assert!(e.contains("Error parsing timestamp"));
}

#[tokio::test]
async fn s3_uploader_signs_put_object_requests() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "original bytes").unwrap();
    let rows = |v: Vec<Value>| FlowValue::Table(weftra_core::value::Table::from_rows(v.into_iter().map(|x| x.as_object().unwrap().clone()).collect()));
    let creds = || vec![("aws_access_key_id", secret("AKIATEST")), ("aws_secret_access_key", secret("wJalr/secret")), ("bucket_name", t("my-bucket"))];
    let m = MockTransport::new();
    m.push(MockResponse::text(200, ""));
    m.push(MockResponse::text(200, ""));
    let mut i = creds();
    i.extend([("data_inputs", rows(vec![json!({"file_path": "/data/dir/a b.txt", "text": "parsed"}), json!({"file_path": "x/y.txt", "text": "more"})])), ("s3_prefix", t("docs/")), ("strip_path", t("true"))]);
    run(&m, "s3bucketuploader", "data", inp(i)).await.unwrap();
    let r = get(&m, 0);
    assert_eq!((r.method, r.url.as_str()), (M::Put, "https://s3.us-east-1.amazonaws.com/my-bucket/docs/a%20b.txt"));
    assert_eq!(r.body.as_ref().unwrap().as_ref(), b"parsed");
    let auth = r.header_value("authorization").unwrap();
    assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIATEST/") && auth.contains("/us-east-1/s3/aws4_request") && !auth.contains("wJalr"), "{auth}");
    assert!(r.header_value("x-amz-date").is_some() && r.header_value("x-amz-content-sha256").is_some());
    assert_eq!(get(&m, 1).url, "https://s3.us-east-1.amazonaws.com/my-bucket/docs/y.txt");

    // original files come from the file root; the bucket region hint is followed once
    let m = MockTransport::new();
    m.push(MockResponse::text(301, "wrong region").with_header("x-amz-bucket-region", "eu-west-1"));
    m.push(MockResponse::text(200, ""));
    let mut i = creds();
    i.extend([("strategy", t("Store Original File")), ("data_inputs", FlowValue::Data(weftra_core::value::Data::from_map(json!({"file_path": "a.txt"}).as_object().unwrap().clone())))]);
    run_with(opts(&m).with_file_root(dir.path()), "s3bucketuploader", "data", inp(i)).await.unwrap();
    assert_eq!(get(&m, 0).url, "https://s3.us-east-1.amazonaws.com/my-bucket/a.txt");
    let r = get(&m, 1);
    assert_eq!(r.url, "https://s3.eu-west-1.amazonaws.com/my-bucket/a.txt");
    assert_eq!(r.body.as_ref().unwrap().as_ref(), b"original bytes");

    // failures: no secret in the message, bad keys and bucket names are refused before a request
    let m = MockTransport::new();
    m.push(MockResponse::text(403, "SignatureDoesNotMatch wJalr/secret"));
    let mut i = creds();
    i.push(("data_inputs", rows(vec![json!({"file_path": "a.txt", "text": "t"})])));
    let e = run(&m, "s3bucketuploader", "data", inp(i)).await.unwrap_err().to_string();
    assert!(e.contains("403") && !e.contains("wJalr"), "{e}");
    let m = MockTransport::new();
    let mut i = creds();
    i.push(("data_inputs", rows(vec![json!({"file_path": "../../etc/passwd", "text": "t"})])));
    assert!(run(&m, "s3bucketuploader", "data", inp(i)).await.unwrap_err().to_string().contains("'..'"));
    let mut i = vec![("aws_access_key_id", secret("a")), ("aws_secret_access_key", secret("b")), ("bucket_name", t("Bad_Bucket/../x"))];
    i.push(("data_inputs", rows(vec![json!({"file_path": "a", "text": "t"})])));
    assert!(run(&m, "s3bucketuploader", "data", inp(i)).await.unwrap_err().to_string().contains("bucket name"));
    let mut i = creds();
    i.push(("data_inputs", rows(vec![json!({"file_path": "a"})])));
    assert!(run(&m, "s3bucketuploader", "data", inp(i)).await.unwrap_err().to_string().contains("file_path and text"));
    assert!(m.requests().is_empty());
}

//! Behaviour tests of slice (c): knowledge, memory base, splitters, file components.

use std::sync::Arc;

use indexmap::IndexMap;
use weftra_core::value::{Data, Secret, Table};
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, FlowValue};
use serde_json::{json, Value};

use crate::*;

fn secret(s: &str) -> FlowValue {
    FlowValue::Secret(Secret::new(s))
}

fn inputs(pairs: Vec<(&str, FlowValue)>) -> IndexMap<String, FlowValue> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

async fn run_ctx(reg: &ComponentRegistry, ty: &str, output: &str, ctx: ComponentContext) -> Result<FlowValue, ComponentError> {
    reg.get(ty).unwrap().run_output(output, &ctx).await
}

async fn run(reg: &ComponentRegistry, ty: &str, output: &str, inp: IndexMap<String, FlowValue>) -> Result<FlowValue, ComponentError> {
    run_ctx(reg, ty, output, ComponentContext::standalone(&format!("{ty}-1"), inp)).await
}

fn row(pairs: Value) -> FlowValue {
    FlowValue::Data(Data::from_map(pairs.as_object().unwrap().clone()))
}

fn table(v: &FlowValue) -> Table {
    let FlowValue::Table(t) = v else { panic!("table expected, got {v:?}") };
    t.clone()
}

fn texts(v: &FlowValue) -> Vec<String> {
    let FlowValue::List(l) = v else { panic!("list expected, got {v:?}") };
    l.iter().map(|x| x.to_text().unwrap()).collect()
}

fn kb_registry() -> Arc<InMemoryKnowledgeRegistry> {
    let store = Arc::new(nexura_vectorstores::InMemoryVectorStore::new());
    let emb = nexura_llm::ModelRegistry::with_builtins().init_embedding_model("fake:e", &nexura_llm::ProviderOptions::new()).unwrap();
    let kb = Arc::new(nexura_knowledge::KnowledgeBase::new(store, emb, Arc::new(nexura_knowledge::InMemoryFullTextIndex::new())));
    let reg = Arc::new(InMemoryKnowledgeRegistry::new());
    reg.insert(Some("u1"), "docs", kb);
    reg
}

// ---- Knowledge ----------------------------------------------------------------------------------

#[tokio::test]
async fn knowledge_ingests_then_retrieves_with_scores_and_metadata_filter() {
    let kb = kb_registry();
    let reg = builtin_registry(BuiltinOptions::default().with_knowledge_registry(kb.clone()));
    let cols = FlowValue::Json(json!([{"column_name": "body", "vectorize": true, "identifier": false}, {"column_name": "id", "vectorize": "false", "identifier": "true"}]));
    let rows = FlowValue::List(vec![row(json!({"id": "1", "body": "rust is a systems language", "lang": "en"})), row(json!({"id": "2", "body": "les crabes aiment le sable", "lang": "fr"})), row(json!({"id": "3", "body": "rust is a systems language", "lang": "en"}))]);
    let ctx = ComponentContext::standalone("Knowledge-1", inputs(vec![("knowledge_base", "docs".into()), ("mode", "Ingest".into()), ("input_df", rows), ("column_config", cols), ("metadata_json", "{\"tag\": \"t1\"}".into())])).with_user_id("u1");
    let v = run_ctx(&reg, "Knowledge", "dataframe_output", ctx).await.unwrap();
    let FlowValue::Data(d) = v else { panic!() };
    assert_eq!(d.data["kb_name"], "docs");
    assert_eq!(d.data["rows"], 3);
    assert!(d.data["chunks_created"].as_u64().unwrap() >= 2);
    assert_eq!(d.data["skipped"], 1);
    assert_eq!(d.data["config_columns"], 2);

    // retrieve (the same component, mode Retrieve; either output dispatches on the mode)
    let ctx = ComponentContext::standalone("Knowledge-1", inputs(vec![("knowledge_base", "docs".into()), ("mode", "Retrieve".into()), ("search_query", "rust systems".into()), ("top_k", FlowValue::Number(3.into()))])).with_user_id("u1");
    let t = table(&run_ctx(&reg, "Knowledge", "retrieve_data", ctx).await.unwrap());
    assert!(!t.rows.is_empty());
    assert!(t.rows[0]["content"].as_str().unwrap().contains("rust"));
    assert!(t.rows[0]["_score"].is_number());
    assert_eq!(t.rows[0]["tag"], "t1");
    // metadata filter keeps only the French row
    let ctx = ComponentContext::standalone("Knowledge-1", inputs(vec![("knowledge_base", "docs".into()), ("mode", "Retrieve".into()), ("search_query", "sable".into()), ("metadata_filter", "{\"lang\": \"fr\"}".into())])).with_user_id("u1");
    let t = table(&run_ctx(&reg, "Knowledge", "retrieve_data", ctx).await.unwrap());
    assert!(t.rows.iter().all(|r| r["lang"] == "fr"), "{t:?}");
    // another user cannot see the base
    let ctx = ComponentContext::standalone("Knowledge-1", inputs(vec![("knowledge_base", "docs".into()), ("mode", "Retrieve".into()), ("search_query", "rust".into())])).with_user_id("u2");
    assert!(run_ctx(&reg, "Knowledge", "retrieve_data", ctx).await.is_err());
}

#[tokio::test]
async fn knowledge_ingestion_is_fixed_to_ingest_and_validates_columns() {
    let kb = kb_registry();
    let reg = builtin_registry(BuiltinOptions::default().with_knowledge_registry(kb));
    let cols = FlowValue::Json(json!([{"column_name": "missing", "vectorize": true, "identifier": true}]));
    let ctx = ComponentContext::standalone("KnowledgeIngestion-1", inputs(vec![("knowledge_base", "docs".into()), ("input_df", FlowValue::List(vec![row(json!({"body": "x"}))])), ("column_config", cols)])).with_user_id("u1");
    let e = run_ctx(&reg, "KnowledgeIngestion", "dataframe_output", ctx).await.err().unwrap().to_string();
    assert!(e.contains("Column 'missing' not found"), "{e}");
    // default column config is the `text` column
    let ctx = ComponentContext::standalone("KnowledgeIngestion-1", inputs(vec![("knowledge_base", "docs".into()), ("input_df", FlowValue::List(vec![FlowValue::Data(Data::from_text("hello knowledge"))]))])).with_user_id("u1");
    let v = run_ctx(&reg, "KnowledgeIngestion", "dataframe_output", ctx).await.unwrap();
    let FlowValue::Data(d) = v else { panic!() };
    assert_eq!(d.data["rows"], 1);
    // no registry -> a clear error
    let bare = builtin_registry(BuiltinOptions::default());
    let e = run(&bare, "Knowledge", "dataframe_output", inputs(vec![("knowledge_base", "docs".into())])).await.err().unwrap().to_string();
    assert!(e.contains("knowledge registry"), "{e}");
}

#[tokio::test]
async fn knowledge_mode_switch_updates_visible_fields_and_outputs() {
    let r = builtin_registry(BuiltinOptions::default());
    let node = r.frontend_node("Knowledge").unwrap();
    let n = r.refresh_node("Knowledge", node, "mode", &json!("Retrieve"), None).unwrap();
    assert!(n.field("search_query").unwrap().show.is_true());
    assert!(!n.field("input_df").unwrap().show.is_true());
    assert_eq!(n.outputs().len(), 1);
    assert_eq!(n.outputs()[0].name_str(), "retrieve_data");
    let n = r.refresh_node("Knowledge", n, "mode", &json!("Ingest"), None).unwrap();
    assert!(n.field("input_df").unwrap().show.is_true());
    assert_eq!(n.outputs()[0].name_str(), "dataframe_output");
}

#[tokio::test]
async fn knowledge_base_component_selects_a_named_base_from_the_registry() {
    let kb = kb_registry();
    let reg = builtin_registry(BuiltinOptions::default().with_knowledge_registry(kb.clone()));
    let cols = FlowValue::Json(json!([{"column_name": "text", "vectorize": true, "identifier": true}]));
    let ctx = ComponentContext::standalone("Knowledge-1", inputs(vec![("knowledge_base", "docs".into()), ("input_df", FlowValue::List(vec![FlowValue::Data(Data::from_text("octopus facts and trivia"))])), ("column_config", cols)])).with_user_id("u1");
    run_ctx(&reg, "KnowledgeIngestion", "dataframe_output", ctx).await.unwrap();
    let ctx = ComponentContext::standalone("KnowledgeBase-1", inputs(vec![("knowledge_base", "docs".into()), ("search_query", "octopus".into())])).with_user_id("u1");
    let t = table(&run_ctx(&reg, "KnowledgeBase", "retrieve_data", ctx).await.unwrap());
    assert!(t.rows[0]["content"].as_str().unwrap().contains("octopus"));
}

// ---- MemoryBase ---------------------------------------------------------------------------------

#[tokio::test]
async fn memory_base_filters_by_session_and_can_search_across_sessions() {
    let mb = Arc::new(InMemoryMemoryBases::new());
    let mk = |t: &str, s: &str| {
        let mut d = Data::from_text(t);
        d.data.insert("session_id".into(), json!(s));
        d.data.insert("sender".into(), json!("User"));
        d
    };
    mb.insert(Some("u1"), MemoryBaseInfo { id: "m1".into(), name: "Chat Memory".into(), flow_id: Some("f1".into()) }, vec![mk("likes tea and rust", "s1"), mk("likes coffee", "s2"), mk("rust crab", "s2")]);
    let reg = builtin_registry(BuiltinOptions::default().with_memory_bases(mb));
    let mk_ctx = |filter: bool| ComponentContext::standalone("MemoryBase-1", inputs(vec![("memory_base", "Chat Memory".into()), ("search_query", "rust".into()), ("filter_by_session", FlowValue::Bool(filter)), ("top_k", FlowValue::Number(5.into()))])).with_user_id("u1").with_flow_id("f1").with_session_id("s2");
    let t = table(&run_ctx(&reg, "MemoryBase", "retrieve_data", mk_ctx(true)).await.unwrap());
    assert_eq!(t.rows.len(), 2);
    assert_eq!(t.rows[0]["content"], "rust crab");
    assert_eq!(t.rows[0]["session_id"], "s2");
    let t = table(&run_ctx(&reg, "MemoryBase", "retrieve_data", mk_ctx(false)).await.unwrap());
    assert_eq!(t.rows.len(), 3);
    assert_eq!(t.rows[0]["content"], "likes tea and rust");
    // not attached to this flow
    let ctx = ComponentContext::standalone("MemoryBase-1", inputs(vec![("memory_base", "Chat Memory".into()), ("search_query", "x".into())])).with_user_id("u1").with_flow_id("other");
    assert!(run_ctx(&reg, "MemoryBase", "retrieve_data", ctx).await.err().unwrap().to_string().contains("not attached"));
}

// ---- splitters ----------------------------------------------------------------------------------

fn doc(text: &str) -> FlowValue {
    row(json!({"text": text, "source": "a.txt"}))
}

#[tokio::test]
async fn character_splitter_boundaries_and_separator_unescape() {
    let reg = builtin_registry(BuiltinOptions::default());
    let text = "aaaa bbbb\n\ncccc dddd\n\neeee";
    let v = run(&reg, "CharacterTextSplitter", "data", inputs(vec![("data_input", doc(text)), ("chunk_size", FlowValue::Number(12.into())), ("chunk_overlap", FlowValue::Number(0.into()))])).await.unwrap();
    assert_eq!(texts(&v), ["aaaa bbbb", "cccc dddd", "eeee"]);
    // metadata survives
    let FlowValue::List(l) = &v else { panic!() };
    let FlowValue::Data(d) = &l[0] else { panic!() };
    assert_eq!(d.data["source"], "a.txt");
    // an escaped separator typed in the UI
    let v = run(&reg, "CharacterTextSplitter", "data", inputs(vec![("data_input", doc("a|b|c")), ("separator", "|".into()), ("chunk_size", FlowValue::Number(1.into())), ("chunk_overlap", FlowValue::Number(0.into()))])).await.unwrap();
    assert_eq!(texts(&v), ["a", "b", "c"]);
    let v = run(&reg, "CharacterTextSplitter", "data", inputs(vec![("data_input", doc("x\ny\nz")), ("separator", "\\n".into()), ("chunk_size", FlowValue::Number(1.into())), ("chunk_overlap", FlowValue::Number(0.into()))])).await.unwrap();
    assert_eq!(texts(&v), ["x", "y", "z"]);
}

#[tokio::test]
async fn recursive_splitter_falls_back_to_finer_separators_with_overlap() {
    let reg = builtin_registry(BuiltinOptions::default());
    let text = "one two three four five six seven eight nine ten";
    let v = run(&reg, "RecursiveCharacterTextSplitter", "data", inputs(vec![("data_input", doc(text)), ("chunk_size", FlowValue::Number(20.into())), ("chunk_overlap", FlowValue::Number(0.into()))])).await.unwrap();
    let chunks = texts(&v);
    assert!(chunks.len() >= 3);
    assert!(chunks.iter().all(|c| c.chars().count() <= 20), "{chunks:?}");
    assert_eq!(chunks.join(" "), text);
    let v = run(&reg, "RecursiveCharacterTextSplitter", "data", inputs(vec![("data_input", doc(text)), ("chunk_size", FlowValue::Number(20.into())), ("chunk_overlap", FlowValue::Number(8.into()))])).await.unwrap();
    let overlapped = texts(&v);
    assert!(overlapped.len() > chunks.len());
    // custom separators
    let v = run(&reg, "RecursiveCharacterTextSplitter", "data", inputs(vec![("data_input", doc("a;b;c")), ("separators", FlowValue::List(vec![";".into()])), ("chunk_size", FlowValue::Number(1.into())), ("chunk_overlap", FlowValue::Number(0.into()))])).await.unwrap();
    assert_eq!(texts(&v).len(), 3);
}

#[tokio::test]
async fn language_splitter_breaks_python_at_definitions() {
    let reg = builtin_registry(BuiltinOptions::default());
    let code = "import os\n\nclass A:\n    x = 1\n\ndef f():\n    return 1\n\ndef g():\n    return 2\n";
    let v = run(&reg, "LanguageRecursiveTextSplitter", "data", inputs(vec![("data_input", doc(code)), ("code_language", "python".into()), ("chunk_size", FlowValue::Number(30.into())), ("chunk_overlap", FlowValue::Number(0.into()))])).await.unwrap();
    let chunks = texts(&v);
    assert!(chunks.len() >= 3, "{chunks:?}");
    assert!(chunks.iter().any(|c| c.starts_with("def f")));
    assert!(chunks.iter().any(|c| c.starts_with("def g")));
    // a language from the extra table
    let go = "package main\nfunc a() {}\nfunc b() {}\n";
    let v = run(&reg, "LanguageRecursiveTextSplitter", "data", inputs(vec![("data_input", doc(go)), ("code_language", "go".into()), ("chunk_size", FlowValue::Number(20.into())), ("chunk_overlap", FlowValue::Number(0.into()))])).await.unwrap();
    assert!(texts(&v).iter().any(|c| c.starts_with("func a")));
    assert!(run(&reg, "LanguageRecursiveTextSplitter", "data", inputs(vec![("data_input", doc("x")), ("code_language", "klingon".into())])).await.is_err());
}

#[tokio::test]
async fn natural_language_splitter_packs_sentences() {
    let reg = builtin_registry(BuiltinOptions::default());
    let text = "First sentence here. Second one follows! Is a third? Yes, a fourth.";
    let v = run(&reg, "NaturalLanguageTextSplitter", "data", inputs(vec![("data_input", doc(text)), ("chunk_size", FlowValue::Number(45.into())), ("chunk_overlap", FlowValue::Number(0.into())), ("separator", " ".into())])).await.unwrap();
    let chunks = texts(&v);
    assert_eq!(chunks.len(), 2, "{chunks:?}");
    assert_eq!(chunks[0], "First sentence here. Second one follows!");
    assert_eq!(chunks[1], "Is a third? Yes, a fourth.");
}

#[tokio::test]
async fn semantic_splitter_breaks_at_the_largest_embedding_jumps() {
    let reg = builtin_registry(BuiltinOptions::default());
    // 2-d embeddings scripted per sentence: two topics
    struct Scripted;
    #[async_trait::async_trait]
    impl nexura_core::EmbeddingModel for Scripted {
        fn model_id(&self) -> &str {
            "scripted"
        }
        async fn embed(&self, texts: &[String], _p: nexura_core::EmbedPurpose, _c: &nexura_core::ExecutionContext) -> nexura_core::Result<nexura_core::EmbeddingResult> {
            let vectors = texts.iter().map(|t| if t.contains("cat") || t.contains("dog") { vec![1.0, 0.0] } else { vec![0.0, 1.0] }).collect();
            Ok(nexura_core::EmbeddingResult { vectors, usage: None, model: None })
        }
    }
    let emb = FlowValue::Embeddings(Arc::new(Scripted));
    let text = "The cat sat. A dog ran. Stocks rose today. Bonds fell too.";
    let v = run(&reg, "SemanticTextSplitter", "chunks", inputs(vec![("data_inputs", FlowValue::List(vec![doc(text)])), ("embeddings", emb), ("breakpoint_threshold_type", "percentile".into()), ("breakpoint_threshold_amount", FlowValue::Number(serde_json::Number::from_f64(90.0).unwrap())), ("number_of_chunks", FlowValue::Null)])).await.unwrap();
    assert_eq!(texts(&v), ["The cat sat. A dog ran.", "Stocks rose today. Bonds fell too."]);
}

#[tokio::test]
async fn html_link_extractor_collects_unique_links_without_fragments() {
    let reg = builtin_registry(BuiltinOptions::default());
    let html = r##"<a href="https://a.test/x#top">A</a> <a href='/rel'>B</a> <a href="https://a.test/x#bottom">dup</a> <a name="no-href">C</a>"##;
    let v = run(&reg, "HtmlLinkExtractor", "data", inputs(vec![("data_input", doc(html))])).await.unwrap();
    let FlowValue::List(l) = v else { panic!() };
    let FlowValue::Data(d) = &l[0] else { panic!() };
    assert_eq!(d.data["links"], json!([{"kind": "hyperlink", "direction": "out", "tag": "https://a.test/x"}, {"kind": "hyperlink", "direction": "out", "tag": "/rel"}]));
}

// ---- files --------------------------------------------------------------------------------------

#[tokio::test]
async fn save_to_file_writes_every_local_format_and_appends() {
    let dir = tempfile::tempdir().unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let table_in = FlowValue::Table(Table::from_rows(vec![json!({"a": 1, "b": "x,y"}).as_object().unwrap().clone(), json!({"a": 2, "b": "z"}).as_object().unwrap().clone()]));
    let go = |name: &str, fmt: &str, input: FlowValue, append: bool| {
        let reg = &reg;
        let name = name.to_owned();
        let fmt = fmt.to_owned();
        async move { run(reg, "SaveToFile", "message", inputs(vec![("input", input), ("file_name", name.into()), ("local_format", fmt.into()), ("append_mode", FlowValue::Bool(append))])).await }
    };
    let m = go("t", "csv", table_in.clone(), false).await.unwrap().to_text().unwrap();
    assert!(m.starts_with("DataFrame saved successfully as 't.csv'"), "{m}");
    assert_eq!(std::fs::read_to_string(dir.path().join("t.csv")).unwrap(), "a,b\n1,\"x,y\"\n2,z\n");
    let m = go("t", "csv", table_in.clone(), true).await.unwrap().to_text().unwrap();
    assert!(m.contains("appended to"), "{m}");
    assert_eq!(std::fs::read_to_string(dir.path().join("t.csv")).unwrap(), "a,b\n1,\"x,y\"\n2,z\n1,\"x,y\"\n2,z\n");
    go("t", "json", table_in.clone(), false).await.unwrap();
    let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("t.json")).unwrap()).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 2);
    go("t", "json", table_in.clone(), true).await.unwrap();
    let v: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join("t.json")).unwrap()).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 4);
    go("t", "markdown", table_in.clone(), false).await.unwrap();
    assert!(std::fs::read_to_string(dir.path().join("t.markdown")).unwrap().starts_with("| a | b |\n| --- | --- |\n| 1 | x,y |"));
    go("note", "txt", FlowValue::Message(weftra_core::value::LfMessage::new("hello")), false).await.unwrap();
    assert_eq!(std::fs::read_to_string(dir.path().join("note.txt")).unwrap(), "hello");
    // a Message cannot be saved as csv; Data can
    assert!(go("bad", "csv", FlowValue::Message(weftra_core::value::LfMessage::new("x")), false).await.is_err());
    go("d", "json", row(json!({"k": "v"})), false).await.unwrap();
    assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(dir.path().join("d.json")).unwrap()).unwrap(), json!({"k": "v"}));
    // excel is refused with a message, paths are refused
    assert!(go("x", "excel", table_in.clone(), false).await.err().unwrap().to_string().contains("spreadsheet"));
    assert!(go("../evil", "csv", table_in, false).await.err().unwrap().to_string().contains("file name only"));
}

#[tokio::test]
async fn save_to_file_goes_through_the_host_file_store_when_present() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(DirFileStore::new(dir.path()));
    let reg = builtin_registry(BuiltinOptions::default().with_file_store(store.clone()));
    let ctx = ComponentContext::standalone("SaveToFile-1", inputs(vec![("input", FlowValue::Message(weftra_core::value::LfMessage::new("stored"))), ("file_name", "n".into()), ("local_format", "txt".into())])).with_user_id("u1");
    let m = run_ctx(&reg, "SaveToFile", "message", ctx).await.unwrap().to_text().unwrap();
    assert!(m.contains("n.txt"), "{m}");
    let rec_path = m.rsplit(" at ").next().unwrap().trim();
    assert_eq!(std::fs::read_to_string(rec_path).unwrap(), "stored");
}

#[cfg(feature = "integrations")]
#[tokio::test]
async fn save_to_file_s3_puts_a_signed_object() {
    use nexura_core::http::{MockResponse, MockTransport};
    let mock = MockTransport::new();
    mock.push(MockResponse::text(200, ""));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let loc = FlowValue::Json(json!([{"name": "AWS", "icon": "Amazon"}]));
    let v = run(&reg, "SaveToFile", "message", inputs(vec![("storage_location", loc), ("input", FlowValue::Message(weftra_core::value::LfMessage::new("to s3"))), ("file_name", "report".into()), ("aws_format", "txt".into()), ("aws_access_key_id", secret("AKIAEXAMPLE")), ("aws_secret_access_key", secret("s3-secret")), ("bucket_name", "my-bucket".into()), ("aws_region", "eu-west-1".into()), ("s3_prefix", "out".into())])).await.unwrap();
    assert!(v.to_text().unwrap().contains("'out/report.txt'"));
    let r = &mock.requests()[0];
    assert_eq!(r.method.as_str(), "PUT");
    assert_eq!(r.url, "https://s3.eu-west-1.amazonaws.com/my-bucket/out/report.txt");
    assert_eq!(r.body.as_ref().unwrap().as_ref(), b"to s3");
    assert!(r.header_value("authorization").unwrap().starts_with("AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/"));
    assert!(!format!("{:?}", r.headers).contains("s3-secret"));
}

#[tokio::test]
async fn file_content_retriever_uses_the_file_data_map_then_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("t.csv"), "a,b\n1,2\n3,4\n").unwrap();
    std::fs::write(dir.path().join("j.json"), "[{\"k\": 1}]").unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let known = FlowValue::List(vec![row(json!({"file_path": "/data/report.txt", "text": "from the map"}))]);
    let v = run(&reg, "FileContentRetriever", "content", inputs(vec![("file_data", known.clone()), ("file_path", "/data/report.txt".into())])).await.unwrap();
    assert_eq!(v.to_text().unwrap(), "from the map");
    // matched by base name
    let v = run(&reg, "FileContentRetriever", "content", inputs(vec![("file_data", known), ("file_path", "report.txt".into())])).await.unwrap();
    assert_eq!(v.to_text().unwrap(), "from the map");
    let v = run(&reg, "FileContentRetriever", "content", inputs(vec![("file_path", "t.csv".into())])).await.unwrap();
    assert_eq!(v.to_text().unwrap(), "a,b\n1,2\n3,4\n");
    let t = table(&run(&reg, "FileContentRetriever", "dataframe", inputs(vec![("file_path", "t.csv".into())])).await.unwrap());
    assert_eq!(t.rows.len(), 2);
    assert_eq!(t.rows[1]["b"], "4");
    let t = table(&run(&reg, "FileContentRetriever", "dataframe", inputs(vec![("file_path", "j.json".into())])).await.unwrap());
    assert_eq!(t.rows[0]["k"], 1);
    assert!(run(&reg, "FileContentRetriever", "content", inputs(vec![("file_path", "../outside.txt".into())])).await.is_err());
    assert!(run(&reg, "FileContentRetriever", "content", inputs(vec![("file_path", "nope.txt".into())])).await.err().unwrap().to_string().contains("not found"));
}

#[tokio::test]
async fn csv_and_json_loaders_take_exactly_one_source() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("x.csv"), "name,note\nann,hi\nbob,yo\n").unwrap();
    std::fs::write(dir.path().join("x.json"), "{\"a\": 1}").unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let v = run(&reg, "CSVtoData", "data_list", inputs(vec![("csv_path", "x.csv".into()), ("text_key", "note".into())])).await.unwrap();
    assert_eq!(texts(&v), ["hi", "yo"]);
    let v = run(&reg, "CSVtoData", "data_list", inputs(vec![("csv_string", "a,b\n1,2".into())])).await.unwrap();
    let FlowValue::List(l) = v else { panic!() };
    assert_eq!(l.len(), 1);
    assert!(run(&reg, "CSVtoData", "data_list", inputs(vec![("csv_string", "a\n1".into()), ("csv_path", "x.csv".into())])).await.err().unwrap().to_string().contains("exactly one"));
    assert!(run(&reg, "CSVtoData", "data_list", inputs(vec![("csv_path", "x.json".into())])).await.err().unwrap().to_string().contains("CSV file"));
    let v = run(&reg, "JSONtoData", "data", inputs(vec![("json_path", "x.json".into())])).await.unwrap();
    let FlowValue::Data(d) = v else { panic!() };
    assert_eq!(d.data["a"], 1);
    let v = run(&reg, "JSONtoData", "data", inputs(vec![("json_string", "[{\"a\":1},{\"a\":2}]".into())])).await.unwrap();
    assert!(matches!(v, FlowValue::List(l) if l.len() == 2));
    assert!(run(&reg, "JSONtoData", "data", inputs(vec![("json_string", "{nope".into())])).await.is_err());
}

#[tokio::test]
async fn video_file_returns_the_path_row_and_rejects_other_extensions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("clip.mp4"), b"x").unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let t = table(&run(&reg, "VideoFile", "dataframe", inputs(vec![("file_path", "clip.mp4".into())])).await.unwrap());
    assert!(t.rows[0]["file_path"].as_str().unwrap().ends_with("clip.mp4"));
    assert!(run(&reg, "VideoFile", "dataframe", inputs(vec![("file_path", "doc.pdf".into())])).await.is_err());
}

#[cfg(feature = "integrations")]
#[tokio::test]
async fn file_system_tool_exposes_sandboxed_tools_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let reg = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let v = run(&reg, "FileSystemTool", "tools", inputs(vec![("root_path", "ws".into())])).await.unwrap();
    let FlowValue::Tools(t) = v else { panic!() };
    assert!(t.len() >= 3);
    let ro = run(&reg, "FileSystemTool", "tools", inputs(vec![("read_only", FlowValue::Bool(true))])).await.unwrap();
    let FlowValue::Tools(r) = ro else { panic!() };
    assert!(r.len() < t.len() + 5 && !r.is_empty());
    let m = run(&reg, "FileSystemTool", "metadata", inputs(vec![("read_only", FlowValue::Bool(true))])).await.unwrap();
    let FlowValue::Data(d) = m else { panic!() };
    assert_eq!(d.data["tools"], json!(["read_file", "glob_search", "grep_search"]));
    assert!(run(&reg, "FileSystemTool", "tools", inputs(vec![("root_path", "../x".into())])).await.is_err());
    let _ = secret("unused");
}


// ---- vector stores wired in this slice ---------------------------------------------------------

fn fake_emb(reg_opts: &BuiltinOptions) -> FlowValue {
    FlowValue::Embeddings(reg_opts.models.init_embedding_model("fake:e", &nexura_llm::ProviderOptions::new().extra("dimensions", json!(8))).unwrap())
}

#[tokio::test]
async fn faiss_persists_json_and_searches_after_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let opts = BuiltinOptions::default().with_file_root(dir.path());
    let reg = builtin_registry(opts.clone());
    let rows = FlowValue::List(vec![row(json!({"text": "alpha beta gamma"})), row(json!({"text": "delta epsilon"}))]);
    let ingest = run(&reg, "FAISS", "search_results", inputs(vec![("index_name", "idx".into()), ("persist_directory", "store".into()), ("embedding", fake_emb(&opts)), ("ingest_data", rows), ("search_query", "alpha beta gamma".into()), ("number_of_results", FlowValue::Number(1.into()))])).await.unwrap();
    assert_eq!(texts(&ingest), ["alpha beta gamma"]);
    assert!(dir.path().join("store").join("idx.json").exists());
    // a new registry (fresh in-memory state) reads the persisted index
    let reg2 = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let v = run(&reg2, "FAISS", "search_results", inputs(vec![("index_name", "idx".into()), ("persist_directory", "store".into()), ("embedding", fake_emb(&opts)), ("search_query", "delta epsilon".into()), ("number_of_results", FlowValue::Number(1.into()))])).await.unwrap();
    assert_eq!(texts(&v), ["delta epsilon"]);
}

#[cfg(feature = "supabase")]
#[tokio::test]
async fn supabase_store_talks_postgrest_with_the_service_key() {
    use nexura_core::http::{Method, MockResponse, MockTransport};
    let mock = MockTransport::new();
    mock.route_always(Method::Get, "/rest/v1/docs", MockResponse::json(200, json!([])));
    mock.route_always(Method::Post, "/rest/v1/rpc/match_docs", MockResponse::json(200, json!([])));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let reg = builtin_registry(opts.clone());
    let _ = run(&reg, "SupabaseVectorStore", "search_results", inputs(vec![("supabase_url", "https://proj.supabase.co".into()), ("supabase_service_key", secret("svc-key")), ("table_name", "docs".into()), ("embedding", fake_emb(&opts)), ("search_query", "hello".into())])).await;
    let reqs = mock.requests();
    assert!(!reqs.is_empty());
    assert!(reqs.iter().all(|r| r.url.starts_with("https://proj.supabase.co/rest/v1/")), "{:?}", reqs.iter().map(|r| &r.url).collect::<Vec<_>>());
    assert!(reqs.iter().all(|r| r.header_value("apikey") == Some("svc-key")));
}

#[cfg(feature = "astra")]
#[tokio::test]
async fn hcd_authenticates_with_the_cassandra_token_format() {
    use nexura_core::http::{MockResponse, MockTransport};
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"status": {"collections": []}})));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let reg = builtin_registry(opts.clone());
    let _ = run(&reg, "HCD", "search_results", inputs(vec![("collection_name", "c1".into()), ("username", "hcd-superuser".into()), ("password", secret("hcd-pass")), ("api_endpoint", secret("https://hcd.example:8181")), ("embedding", fake_emb(&opts)), ("search_query", "q".into())])).await;
    let r = &mock.requests()[0];
    assert!(r.url.starts_with("https://hcd.example:8181/api/json/v1/default_namespace"), "{}", r.url);
    // Cassandra:<base64 user>:<base64 password>
    assert_eq!(r.header_value("token"), Some("Cassandra:aGNkLXN1cGVydXNlcg==:aGNkLXBhc3M="));
}

#[tokio::test]
async fn new_store_components_report_missing_fields_without_values() {
    let reg = builtin_registry(BuiltinOptions::default());
    let opts = BuiltinOptions::default();
    for (ty, secret_field) in [("SupabaseVectorStore", "supabase_service_key"), ("HCD", "password"), ("Valkey", "valkey_server_url"), ("Cassandra", "token")] {
        let e = run(&reg, ty, "search_results", inputs(vec![("embedding", fake_emb(&opts)), (secret_field, secret("sekret-value")), ("search_query", "q".into())])).await.err().unwrap_or_else(|| panic!("{ty} must fail")).to_string();
        assert!(!e.contains("sekret-value"), "{ty}: {e}");
    }
}


// ---- Unstructured / Docling Serve -----------------------------------------------------------------

#[tokio::test]
async fn unstructured_posts_multipart_with_the_api_key_header() {
    use nexura_core::http::{MockResponse, MockTransport};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.pdf"), b"%PDF-1.4 hello").unwrap();
    std::fs::write(dir.path().join("b.xyz"), b"nope").unwrap();
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!([{"type": "Title", "element_id": "e1", "text": "Hello", "metadata": {"page_number": 1, "filename": "a.pdf"}}, {"type": "NarrativeText", "element_id": "e2", "text": "World", "metadata": {"page_number": 1}}])));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()).with_file_root(dir.path()));
    let v = run(&reg, "Unstructured", "dataframe", inputs(vec![("api_key", secret("un-key")), ("path", FlowValue::List(vec!["a.pdf".into(), "b.xyz".into()])), ("chunking_strategy", "by_title".into()), ("unstructured_args", FlowValue::Json(json!({"strategy": "fast"})))])).await.unwrap();
    let t = table(&v);
    assert_eq!(t.rows.len(), 2);
    assert_eq!(t.rows[0]["text"], "Hello");
    assert_eq!(t.rows[0]["file_path"], "a.pdf");
    assert_eq!(t.rows[0]["page_number"], 1);
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1, "the unsupported .xyz file is skipped");
    assert_eq!(reqs[0].url, "https://api.unstructuredapp.io/general/v0/general");
    assert_eq!(reqs[0].header_value("unstructured-api-key"), Some("un-key"));
    let body = String::from_utf8_lossy(reqs[0].body.as_ref().unwrap()).into_owned();
    assert!(body.contains("name=\"files\"; filename=\"a.pdf\""));
    assert!(body.contains("name=\"chunking_strategy\"\r\n\r\nby_title"));
    assert!(body.contains("name=\"strategy\"\r\n\r\nfast"));
    // errors do not echo the key; silent_errors skips the failing file
    mock.push(MockResponse::text(401, "bad un-key"));
    let e = run(&reg, "Unstructured", "dataframe", inputs(vec![("api_key", secret("un-key")), ("path", FlowValue::List(vec!["a.pdf".into()]))])).await.err().unwrap().to_string();
    assert!(!e.contains("un-key") || e.contains("[redacted]"), "{e}");
    mock.push(MockResponse::text(500, "down"));
    let t = table(&run(&reg, "Unstructured", "dataframe", inputs(vec![("api_key", secret("un-key")), ("path", FlowValue::List(vec!["a.pdf".into()])), ("silent_errors", FlowValue::Bool(true))])).await.unwrap());
    assert!(t.rows.is_empty());
}

#[tokio::test]
async fn docling_serve_uploads_polls_and_fetches_the_result() {
    use nexura_core::http::{MockResponse, MockTransport};
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("d.docx"), b"PKdocx").unwrap();
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"task_id": "t-1", "task_status": "pending"})));
    mock.push(MockResponse::json(200, json!({"task_id": "t-1", "task_status": "success"})));
    mock.push(MockResponse::json(200, json!({"document": {"md_content": "# Title", "json_content": {"name": "d"}}, "status": "success"})));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc()).with_file_root(dir.path()).allow_private_hosts(true);
    let reg = builtin_registry(opts);
    let headers = FlowValue::Json(json!([{"key": "X-Api-Key", "value": "docling-secret"}]));
    let v = run(&reg, "DoclingRemote", "dataframe", inputs(vec![("api_url", "http://docling.internal:5001/".into()), ("path", FlowValue::List(vec!["d.docx".into()])), ("api_headers", headers), ("docling_serve_opts", FlowValue::Json(json!({"do_ocr": false})))])).await.unwrap();
    let t = table(&v);
    assert_eq!(t.rows[0]["text"], "# Title");
    assert_eq!(t.rows[0]["doc"], json!({"name": "d"}));
    assert_eq!(t.rows[0]["task_id"], "t-1");
    let reqs = mock.requests();
    assert_eq!(reqs[0].url, "http://docling.internal:5001/v1/convert/file/async");
    assert_eq!(reqs[0].header_value("x-api-key"), Some("docling-secret"));
    let body = String::from_utf8_lossy(reqs[0].body.as_ref().unwrap()).into_owned();
    assert!(body.contains("name=\"files\"; filename=\"d.docx\""));
    assert!(body.contains("name=\"do_ocr\"\r\n\r\nfalse"));
    assert_eq!(reqs[1].url, "http://docling.internal:5001/v1/status/poll/t-1");
    assert_eq!(reqs[2].url, "http://docling.internal:5001/v1/result/t-1");
    // a task id skips the upload; private hosts are blocked by default
    mock.push(MockResponse::json(200, json!({"task_status": "success"})));
    mock.push(MockResponse::json(200, json!({"document": {"md_content": "again"}, "status": "success"})));
    let t = table(&run(&reg, "DoclingRemote", "dataframe", inputs(vec![("api_url", "http://docling.internal:5001".into()), ("task_id", "t-9".into())])).await.unwrap());
    assert_eq!(t.rows[0]["text"], "again");
    let strict = builtin_registry(BuiltinOptions::default().with_file_root(dir.path()));
    let e = run(&strict, "DoclingRemote", "dataframe", inputs(vec![("api_url", "http://127.0.0.1:5001".into()), ("path", FlowValue::List(vec!["d.docx".into()]))])).await.err().unwrap().to_string();
    assert!(e.contains("blocked"), "{e}");
}

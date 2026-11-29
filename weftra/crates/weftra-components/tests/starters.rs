//! Golden tests for the 27 Langflow starter projects (spec 10, 3.8). Every starter in
//! `weftra/fixtures/starters/` (code fields stripped; override the directory with
//! `WEFTRA_STARTERS_DIR`) must import losslessly, register every node type (except the keys other
//! slices still build, listed per starter), layer exactly as recorded in
//! `tests/fixtures/starters/<name>.layers.json` (re-record with `WEFTRA_RECORD_STARTERS=1`), and,
//! when offline-runnable, run with the fake model override, MockTransport and in-memory host services.
#![cfg(all(feature = "ext-a", feature = "openai"))]

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nexura_core::http::{Method, MockResponse, MockTransport};
use weftra_components::*;
use weftra_core::events::{BuildEvent, VecSink};
use weftra_core::graph::VId;
use weftra_core::sort;
use weftra_core::tweaks::Tweaks;
use weftra_core::wire::{FlowDoc, NodeKind};
use weftra_core::{FlowEngine, RunRequest};
use serde_json::{json, Map, Value};

/// Keys other slices (S2 / S3) still have to register, per starter.
const MISSING: &[(&str, &[&str])] = &[
    ("Content Aggregator", &["UnifiedWebSearch", "SaveToFile"]),
    ("Custom Component Generator", &["MemoryBase"]),
    ("Deep Research Agent", &["UnifiedWebSearch"]),
    ("Document Q&A", &["Knowledge"]),
    ("Instagram Copywriter", &["UnifiedWebSearch"]),
    ("Knowledge Retrieval", &["Knowledge"]),
    ("Market Research", &["UnifiedWebSearch"]),
    ("Meeting Summary", &["AssemblyAITranscriber", "MemoryBase"]),
    ("Memory Chatbot", &["MemoryBase"]),
    ("Price Deal Finder", &["MemoryBase", "UnifiedWebSearch"]),
    ("Research Translation Loop", &["ArXivComponent"]),
    ("Sequential Tasks Agents", &["UnifiedWebSearch"]),
    ("Simple Agent", &["UnifiedWebSearch"]),
    ("Social Media Agent", &["UnifiedWebSearch"]),
    ("Travel Planning Agents", &["UnifiedWebSearch"]),
    ("Vector Store RAG", &["Knowledge"]),
];

fn starters_dir() -> PathBuf {
    match std::env::var("WEFTRA_STARTERS_DIR") {
        Ok(d) if !d.is_empty() => PathBuf::from(d),
        _ => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/starters"),
    }
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/starters")
}

fn starter_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(starters_dir())
        .expect("starters directory")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.strip_suffix(".json")).map(str::to_owned))
        .collect();
    names.sort();
    names
}

fn load(name: &str) -> (Value, FlowDoc) {
    let raw = std::fs::read_to_string(starters_dir().join(format!("{name}.json"))).unwrap_or_else(|e| panic!("{name}: {e}"));
    let v: Value = serde_json::from_str(&raw).unwrap();
    let doc: FlowDoc = serde_json::from_value(v.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
    (v, doc)
}

fn missing_for(name: &str) -> &'static [&'static str] {
    MISSING.iter().find(|(n, _)| *n == name).map(|(_, m)| *m).unwrap_or(&[])
}

#[test]
fn all_27_starters_import_losslessly_and_register() {
    let names = starter_names();
    assert_eq!(names.len(), 27, "{names:?}");
    let reg = builtin_registry(BuiltinOptions::default());
    for name in &names {
        let (raw, doc) = load(name);
        assert_eq!(serde_json::to_value(&doc).unwrap(), raw, "{name}: import is not lossless");
        let mut unknown = BTreeSet::new();
        for n in &doc.data.nodes {
            if n.kind() == NodeKind::Generic && reg.resolve_for_node(&n.id, &n.data).is_none() {
                unknown.insert(n.component_type());
            }
        }
        let allowed: BTreeSet<String> = missing_for(name).iter().map(|s| (*s).to_owned()).collect();
        assert!(unknown.is_subset(&allowed), "{name}: unregistered types {unknown:?} (allowed while other slices build: {allowed:?})");
    }
}

fn layers_of(engine: &FlowEngine, doc: &FlowDoc) -> Value {
    let (g, _) = engine.build_graph(&doc.data, &Tweaks::new()).unwrap();
    let inputs: Vec<VId> = g.vertices.iter().filter(|v| v.is_input).map(|v| v.index).collect();
    let start = sort::find_start_component_id(&g, inputs.iter());
    let s = sort::sort_vertices(&g, None, start).unwrap();
    let ids = |vs: &[VId]| vs.iter().map(|&v| g.vertices[v].id.clone()).collect::<Vec<_>>();
    json!({"layers": s.layers.iter().map(|l| ids(l)).collect::<Vec<_>>(), "to_run": ids(&s.to_run.iter().copied().collect::<Vec<_>>())})
}

#[test]
fn starters_layer_as_recorded() {
    let reg = Arc::new(builtin_registry(BuiltinOptions::default()));
    let engine = FlowEngine::new(reg);
    let record = std::env::var("WEFTRA_RECORD_STARTERS").is_ok_and(|v| v == "1");
    std::fs::create_dir_all(golden_dir()).unwrap();
    for name in starter_names() {
        let (_, doc) = load(&name);
        let got = layers_of(&engine, &doc);
        let path = golden_dir().join(format!("{name}.layers.json"));
        if record {
            std::fs::write(&path, serde_json::to_string_pretty(&got).unwrap() + "\n").unwrap();
            continue;
        }
        let want: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("{name}: no golden layers; run with WEFTRA_RECORD_STARTERS=1"))).unwrap();
        assert_eq!(got, want, "{name}: layers changed");
    }
}

// ---------------------------------------------------------------------------------------------
// offline runs
// ---------------------------------------------------------------------------------------------

const PAGE: &str = "<html><head><title>Docs</title></head><body><h1>Langflow</h1><p>Build agents visually.</p></body></html>";

fn openai_reply() -> Value {
    json!({"id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini", "choices": [{"index": 0, "message": {"role": "assistant", "content": "offline answer"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}})
}

/// Every `load_from_db` variable name of the flow, so credential fields resolve to dummy values.
fn variables_of(doc: &FlowDoc) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for n in &doc.data.nodes {
        for (_, f) in n.data.frontend().fields() {
            if f.is_load_from_db() {
                if let Some(Value::String(s)) = f.value.get() {
                    if !s.is_empty() {
                        out.insert(s.clone(), "offline-test-value".to_owned());
                    }
                }
            }
        }
    }
    out
}

/// The offline model of the golden runs: answers schema requests with a JSON object of the schema's
/// properties (strings `"offline"`, arrays empty), everything else with a short text.
fn offline_models() -> Arc<nexura_llm::ModelRegistry> {
    use nexura_llm::fake::{FakeChatModel, Response};
    let reg = nexura_llm::ModelRegistry::with_builtins();
    reg.register(
        "fake",
        Arc::new(|model, _| {
            let m = FakeChatModel::from_fn(|req| match &req.schema {
                Some(schema) => {
                    let mut obj = Map::new();
                    if let Some(Value::Object(props)) = schema.get("properties") {
                        for (k, p) in props {
                            let v = match p.get("type").and_then(Value::as_str) {
                                Some("array") => json!([]),
                                Some("integer" | "number") => json!(0),
                                Some("boolean") => json!(false),
                                Some("object") => json!({}),
                                _ => json!("offline"),
                            };
                            obj.insert(k.clone(), v);
                        }
                    }
                    Response::text(Value::Object(obj).to_string())
                }
                None => Response::text("Offline answer."),
            })
            .with_model_id(model);
            Ok(Arc::new(m) as Arc<dyn nexura_core::ChatModel>)
        }),
    );
    Arc::new(reg)
}

/// The knowledge base the harness selects on every `Knowledge` node, seeded with a small corpus.
const KB_NAME: &str = "starter-kb";

async fn seeded_knowledge_registry() -> Arc<InMemoryKnowledgeRegistry> {
    let store = Arc::new(nexura_vectorstores::InMemoryVectorStore::new());
    let emb = nexura_llm::ModelRegistry::with_builtins().init_embedding_model("fake:e", &nexura_llm::ProviderOptions::new()).unwrap();
    let kb = Arc::new(nexura_knowledge::KnowledgeBase::new(store, emb, Arc::new(nexura_knowledge::InMemoryFullTextIndex::new())));
    let reg = Arc::new(InMemoryKnowledgeRegistry::new());
    reg.insert(None, KB_NAME, kb.clone());
    let exec = nexura_core::ExecutionContext::new();
    for (title, text) in [
        ("langflow.md", "Langflow is a visual builder for agents and workflows. Components are wired together on a canvas."),
        ("nexura.md", "Nexura-RS re-implements Langflow in Rust and runs flows offline with fake models."),
        ("rag.md", "Retrieval augmented generation looks up relevant chunks in a knowledge base before the model answers."),
    ] {
        kb.ingest(nexura_knowledge::IngestRequest::new(kb_workspace(None), KB_NAME, title, text), &exec).await.unwrap();
    }
    reg
}

/// A scripted AssemblyAI REST API: create a transcript, one `processing` poll, then `completed`.
fn script_assemblyai(mock: &MockTransport) {
    mock.route(Method::Post, "api.assemblyai.com/v2/transcript", MockResponse::json(200, json!({"id": "tr-offline", "status": "queued"})));
    mock.route(Method::Get, "api.assemblyai.com/v2/transcript/tr-offline", MockResponse::json(200, json!({"id": "tr-offline", "status": "processing"})));
    mock.route(
        Method::Get,
        "api.assemblyai.com/v2/transcript/tr-offline",
        MockResponse::json(200, json!({"id": "tr-offline", "status": "completed", "text": "Alice: we ship on Friday. Bob: I will write the release notes."})),
    );
}

/// A scripted Astra Data API: the hybrid `findAndRerank` of the search node answers with two documents.
fn script_astra(mock: &MockTransport) {
    mock.route_always(
        Method::Post,
        "astra-offline.apps.astra.datastax.com/api/json/v1/default_keyspace/hybrid_docs",
        MockResponse::json(200, json!({"data": {"documents": [
            {"_id": "1", "text": "Hybrid search combines vector and lexical matching.", "metadata": {"source": "report.txt"}},
            {"_id": "2", "text": "A reranker re-scores the merged candidates.", "metadata": {"source": "report.txt"}},
        ]}, "status": {"documentResponses": [{"scores": {"$rerank": 0.9}}, {"scores": {"$rerank": 0.5}}]}})),
    );
}

async fn run_starter(name: &str) {
    let (_, doc) = load(name);
    let dir = tempfile::tempdir().unwrap();
    // the user uploads the report to the host file store; the File node then names its id
    let store = Arc::new(DirFileStore::new(dir.path().join("store")));
    let report = store.save(None, "report.txt", b"Quarterly revenue grew 12% to $4.2M; costs fell 3%. Customers praised the new dashboard.".to_vec(), None).await.unwrap();
    let mock = MockTransport::new();
    script_assemblyai(&mock);
    script_astra(&mock);
    mock.route_always(Method::Post, "chat/completions", MockResponse::json(200, openai_reply()));
    mock.route_always(Method::Get, "", MockResponse::text(200, PAGE).with_header("content-type", "text/html"));
    let opts = BuiltinOptions::default()
        .with_models(offline_models())
        .with_model_override("fake")
        .with_transport(mock.clone().arc())
        .with_file_root(dir.path())
        .with_knowledge_registry(seeded_knowledge_registry().await)
        .with_memory_bases(Arc::new(InMemoryMemoryBases::new()))
        .with_file_store(store.clone())
        .with_server_info(Arc::new(StaticServerInfo::new("http://127.0.0.1:7860")))
        .allow_private_hosts(false);
    let reg = Arc::new(builtin_registry(opts.clone()));
    let engine = Arc::new(FlowEngine::new(reg));
    opts.engine.bind(&engine);
    let mut tweaks = Tweaks::new();
    for n in &doc.data.nodes {
        let mut m = Map::new();
        match n.component_type().as_str() {
            "File" => {
                m.insert("path".into(), json!(report.id));
            }
            // the user picks the knowledge base in the node's dropdown
            "Knowledge" | "KnowledgeBase" => {
                m.insert("knowledge_base".into(), json!(KB_NAME));
            }
            // this key field is not a global variable (`load_from_db` off): the user types it
            "AssemblyAITranscriber" => {
                m.insert("api_key".into(), json!("offline-assemblyai-key"));
            }
            // the user fills in the endpoint, token, collection and picks an embedding model; the node searches
            // with Hybrid Search (the starter's default), so no collection metadata call is made
            "AstraDB" => {
                m.insert("api_endpoint".into(), json!("https://astra-offline.apps.astra.datastax.com"));
                m.insert("token".into(), json!("AstraCS:offline-token"));
                m.insert("collection_name".into(), json!("hybrid_docs"));
                m.insert("embedding_model".into(), json!([{"name": "text-embedding-3-small", "provider": "OpenAI", "icon": "OpenAI", "metadata": {}}]));
            }
            _ => continue,
        }
        tweaks.insert(n.id.clone(), m);
    }
    let sink = Arc::new(VecSink::new());
    let req = RunRequest {
        flow_id: Some(format!("starter-{name}")),
        session_id: Some("starter-session".into()),
        tweaks,
        request_variables: variables_of(&doc),
        model_override: Some("fake".into()),
        events: sink.clone(),
        ..RunRequest::with_input("Hello! Please help me with this task.")
    };
    let resp = engine.run(&doc.data, req).await.unwrap_or_else(|e| panic!("{name}: {e}"));
    let names = sink.names();
    assert_eq!(names.first(), Some(&"vertices_sorted"), "{name}");
    assert_eq!(names.last(), Some(&"end"), "{name}");
    let errors: Vec<String> = sink
        .events()
        .iter()
        .filter_map(|e| match e {
            BuildEvent::EndVertex { build_data, .. } if !build_data.valid => Some(format!("{}: {}", build_data.id, build_data.params)),
            BuildEvent::Error(v) => Some(v.to_string()),
            _ => None,
        })
        .collect();
    assert!(errors.is_empty(), "{name}: vertex errors {errors:?}");
    let chat_outputs: Vec<_> = resp.outputs[0].outputs.iter().filter(|r| r.component_id.starts_with("ChatOutput")).collect();
    assert!(!chat_outputs.is_empty(), "{name}: no ChatOutput result");
    assert!(chat_outputs.iter().any(|r| !r.messages.is_empty() && !r.messages[0].message.is_empty()), "{name}: ChatOutput produced no message");
    // the vertices that ran are within the recorded run set
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(golden_dir().join(format!("{name}.layers.json"))).unwrap()).unwrap();
    let to_run: BTreeSet<String> = golden["to_run"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()).collect();
    for e in sink.events() {
        if let BuildEvent::EndVertex { build_data, .. } = e {
            assert!(to_run.contains(&build_data.id), "{name}: {} ran outside the recorded run set", build_data.id);
        }
    }
}

macro_rules! starter {
    ($f:ident, $name:literal) => {
        #[tokio::test]
        async fn $f() {
            run_starter($name).await;
        }
    };
    ($f:ident, $name:literal, $why:literal) => {
        #[tokio::test]
        #[ignore = $why]
        async fn $f() {
            run_starter($name).await;
        }
    };
}

starter!(basic_prompting, "Basic Prompting");
starter!(blog_writer, "Blog Writer");
starter!(content_aggregator, "Content Aggregator");
starter!(custom_component_generator, "Custom Component Generator");
starter!(deep_research_agent, "Deep Research Agent");
starter!(document_qa, "Document Q&A");
starter!(financial_report_parser, "Financial Report Parser");
starter!(hybrid_search_rag, "Hybrid Search RAG");
starter!(image_sentiment_analysis, "Image Sentiment Analysis");
starter!(instagram_copywriter, "Instagram Copywriter");
starter!(knowledge_retrieval, "Knowledge Retrieval");
starter!(market_research, "Market Research");
starter!(meeting_summary, "Meeting Summary");
starter!(memory_chatbot, "Memory Chatbot");
starter!(multi_agent_flow, "Multi Agent Flow");
starter!(portfolio_website_code_generator, "Portfolio Website Code Generator");
starter!(price_deal_finder, "Price Deal Finder");
starter!(research_translation_loop, "Research Translation Loop");
starter!(seo_keyword_generator, "SEO Keyword Generator");
starter!(saas_pricing, "SaaS Pricing");
starter!(sequential_tasks_agents, "Sequential Tasks Agents");
starter!(simple_agent, "Simple Agent");
starter!(social_media_agent, "Social Media Agent");
starter!(text_sentiment_analysis, "Text Sentiment Analysis");
starter!(travel_planning_agents, "Travel Planning Agents");
starter!(twitter_thread_generator, "Twitter Thread Generator");
starter!(vector_store_rag, "Vector Store RAG");

//! Every starter project (`weftra/fixtures/starters`) imported through `POST /api/v1/flows/upload/`
//! and run through `POST /api/v2/workflows` with the server's model override (`--fake-models`), a
//! scripted `MockTransport` and dummy credentials. Starters that need components or harness data not
//! available yet are ignored with the reason (same list as the engine golden test).
#![cfg(feature = "builtin-components")]

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use common::*;
use nexura_core::http::{Method, MockResponse, MockTransport};
use weftra_server::ServerConfig;
use serde_json::{json, Map, Value};

fn starters_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/starters")
}

/// Schema requests get a JSON object of the schema's properties, everything else a short text.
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

/// Every non-empty `load_from_db` variable name of the flow, mapped to a dummy value.
fn globals_of(flow: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for n in flow.pointer("/data/nodes").and_then(Value::as_array).cloned().unwrap_or_default() {
        if let Some(Value::Object(t)) = n.pointer("/data/node/template") {
            for f in t.values() {
                if f.get("load_from_db").and_then(Value::as_bool) == Some(true) {
                    if let Some(v) = f.get("value").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        out.insert(v.to_owned(), "offline-test-value".to_owned());
                    }
                }
            }
        }
    }
    out
}

/// The knowledge base a user creates and fills before running the RAG starters.
const KB_NAME: &str = "starter-kb";

/// Create `KB_NAME` through the API and ingest a small corpus (fake embeddings via `--fake-models`).
async fn seed_knowledge_base(a: &App) {
    let body = json!({"name": KB_NAME, "embedding_provider": "OpenAI", "embedding_model": "text-embedding-3-small", "chunk_size": 200, "chunk_overlap": 20});
    let r = a.post("/api/v1/knowledge_bases", body).await;
    assert_eq!(r.status, StatusCode::CREATED, "create kb: {}", r.text());
    let corpus = "Langflow is a visual builder for agents and workflows. Components are wired together on a canvas. \
                  Nexura-RS re-implements Langflow in Rust and runs flows offline with fake models. \
                  Retrieval augmented generation looks up relevant chunks in a knowledge base before the model answers.";
    let r = a.multipart(&format!("/api/v1/knowledge_bases/{KB_NAME}/ingest"), "corpus.txt", corpus.as_bytes()).await;
    assert_eq!(r.status, StatusCode::OK, "ingest: {}", r.text());
    for _ in 0..400 {
        let runs = a.get(&format!("/api/v1/knowledge_bases/{KB_NAME}/runs")).await.json();
        if !runs[0].is_null() && runs[0]["status"] != "in_progress" {
            assert_eq!(runs[0]["status"], "completed", "ingestion: {runs}");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("knowledge base ingestion did not finish");
}

/// Scripted AssemblyAI (create a transcript, one `processing` poll, then `completed`) and Astra Data API
/// (`findAndRerank` answers two documents). Registered before the catch-all GET route.
fn script_services(mock: &MockTransport) {
    mock.route(Method::Post, "api.assemblyai.com/v2/transcript", MockResponse::json(200, json!({"id": "tr-offline", "status": "queued"})));
    mock.route(Method::Get, "api.assemblyai.com/v2/transcript/tr-offline", MockResponse::json(200, json!({"id": "tr-offline", "status": "processing"})));
    mock.route(
        Method::Get,
        "api.assemblyai.com/v2/transcript/tr-offline",
        MockResponse::json(200, json!({"id": "tr-offline", "status": "completed", "text": "Alice: we ship on Friday. Bob: I will write the release notes."})),
    );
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
    let mock = MockTransport::new();
    script_services(&mock);
    mock.route_always(Method::Post, "chat/completions", MockResponse::json(200, json!({"id": "c1", "object": "chat.completion", "created": 1, "model": "m", "choices": [{"index": 0, "message": {"role": "assistant", "content": "offline answer"}, "finish_reason": "stop"}]})));
    mock.route_always(Method::Get, "", MockResponse::text(200, "<html><body><h1>Docs</h1><p>Build agents visually.</p></body></html>").with_header("content-type", "text/html"));
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("files"));
    cfg.model_override = Some("fake".into());
    let m2 = mock.clone();
    let state = weftra_server::host::builtin_state_with(cfg, move |o| o.with_models(offline_models()).with_transport(m2.arc())).await.unwrap();
    state.set_http_transport(mock.clone().arc());
    let a = App::from_state(state, dir);
    // the user uploads the report through the files API; File nodes then name the returned id
    let up = a.multipart("/api/v2/files", "report.txt", b"Quarterly revenue grew 12% to $4.2M; costs fell 3%. Customers praised the new dashboard.").await;
    assert!(up.status.is_success(), "upload report: {}", up.text());
    let report_id = up.json()["id"].as_str().unwrap().to_owned();
    let needs_kb = std::fs::read_to_string(starters_dir().join(format!("{name}.json"))).unwrap().contains("\"Knowledge");
    if needs_kb {
        seed_knowledge_base(&a).await;
    }
    let raw = std::fs::read(starters_dir().join(format!("{name}.json"))).unwrap();
    let r = a.multipart("/api/v1/flows/upload/", &format!("{name}.json"), &raw).await;
    assert_eq!(r.status, StatusCode::CREATED, "{name}: import {}", r.text());
    let flow = r.json()[0].clone();
    let fid = flow["id"].as_str().unwrap().to_owned();
    let mut tweaks = Map::new();
    for n in flow.pointer("/data/nodes").and_then(Value::as_array).cloned().unwrap_or_default() {
        let id = n["id"].as_str().unwrap().to_owned();
        // what a user does in the UI before running each starter
        match n.pointer("/data/type").and_then(Value::as_str) {
            Some("File") => {
                tweaks.insert(id, json!({"path": report_id}));
            }
            Some("Knowledge" | "KnowledgeBase") => {
                tweaks.insert(id, json!({"knowledge_base": KB_NAME}));
            }
            Some("AssemblyAITranscriber") => {
                tweaks.insert(id, json!({"api_key": "offline-assemblyai-key"}));
            }
            Some("AstraDB") => {
                tweaks.insert(
                    id,
                    json!({"api_endpoint": "https://astra-offline.apps.astra.datastax.com", "token": "AstraCS:offline-token", "collection_name": "hybrid_docs",
                           "embedding_model": [{"name": "text-embedding-3-small", "provider": "OpenAI", "icon": "OpenAI", "metadata": {}}]}),
                );
            }
            _ => {}
        }
    }
    let body = json!({"flow_id": fid, "input_value": "Hello! Please help me with this task.", "mode": "sync", "globals": globals_of(&flow), "tweaks": tweaks, "session_id": "starter"});
    let r = a.post("/api/v2/workflows", body).await;
    assert_eq!(r.status, StatusCode::OK, "{name}: {}", r.text());
    let v = r.json();
    assert_eq!(v["status"], "completed", "{name}: {v}");
    assert_eq!(v["has_errors"], false, "{name}: {}", v["errors"]);
    let texts: Vec<&Value> = v["outputs"].as_object().unwrap().iter().filter(|(k, _)| k.starts_with("ChatOutput")).map(|(_, o)| &o["content"]).collect();
    assert!(texts.iter().any(|t| t.as_str().is_some_and(|s| !s.is_empty())), "{name}: no ChatOutput text in {v}");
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

#[test]
fn every_starter_has_a_test() {
    let mut names: Vec<String> = std::fs::read_dir(starters_dir()).unwrap().filter_map(|e| e.ok()?.file_name().to_str()?.strip_suffix(".json").map(str::to_owned)).collect();
    names.sort();
    assert_eq!(names.len(), 27, "{names:?}");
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

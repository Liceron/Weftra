//! Spec 10 host services (in-memory implementations) and the model override.

use std::collections::BTreeMap;
use std::sync::Arc;

use indexmap::IndexMap;
use weftra_core::value::Data;
use weftra_core::{ComponentContext, FlowValue};
use serde_json::json;

use crate::*;

#[tokio::test]
async fn in_memory_memory_bases_scope_by_user_flow_and_session() {
    let mb = InMemoryMemoryBases::new();
    let row = |t: &str, s: &str| {
        let mut d = Data::from_text(t);
        d.data.insert("session_id".into(), json!(s));
        d
    };
    mb.insert(Some("u1"), MemoryBaseInfo { id: "m1".into(), name: "Mem".into(), flow_id: Some("f1".into()) }, vec![row("likes rust and tea", "s1"), row("likes coffee", "s2"), row("rust crab", "s2")]);
    mb.insert(Some("u2"), MemoryBaseInfo { id: "m2".into(), name: "Other".into(), flow_id: Some("f1".into()) }, vec![]);
    assert_eq!(mb.list(Some("u1"), Some("f1")).await.unwrap().len(), 1);
    assert!(mb.list(Some("u1"), Some("f2")).await.unwrap().is_empty());
    let hits = mb.search(Some("u1"), "m1", "rust tea", 2, None).await.unwrap();
    assert_eq!(hits[0].get_text(), "likes rust and tea");
    let hits = mb.search(Some("u1"), "m1", "rust", 5, Some("s2")).await.unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].get_text(), "rust crab");
    // another user's base is invisible
    assert!(mb.search(Some("u2"), "m1", "rust", 5, None).await.is_err());
}

#[tokio::test]
async fn dir_file_store_saves_and_resolves_per_user() {
    let dir = tempfile::tempdir().unwrap();
    let fs = DirFileStore::new(dir.path());
    let rec = fs.save(Some("u1"), "../../etc/notes.txt", b"hello".to_vec(), Some("text/plain")).await.unwrap();
    assert_eq!(rec.name, "notes.txt");
    assert_eq!(rec.size, 5);
    assert!(rec.path.starts_with(dir.path()));
    assert_eq!(std::fs::read(fs.resolve(Some("u1"), &rec.id).await.unwrap()).unwrap(), b"hello");
    assert!(fs.resolve(Some("u2"), &rec.id).await.is_err());
    assert!(fs.resolve(Some("u1"), "../../../etc/passwd").await.is_err());
}

#[tokio::test]
async fn server_info_mcp_servers_and_flow_loader_defaults() {
    let si = StaticServerInfo::new("http://127.0.0.1:7860/");
    assert_eq!(si.webhook_url("abc").await, "http://127.0.0.1:7860/api/v1/webhook/abc");
    let mcp = InMemoryMcpServers::new();
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), "Bearer x".to_owned());
    mcp.insert(Some("u1"), McpServerConfig { name: "srv".into(), transport: "sse".into(), url: Some("https://mcp.example/sse".into()), headers, ..McpServerConfig::default() });
    assert_eq!(mcp.resolve(Some("u1"), "srv").await.unwrap().transport, "sse");
    assert!(mcp.resolve(Some("u2"), "srv").await.is_err());
    assert_eq!(mcp.list(Some("u1")).await.unwrap(), vec!["srv".to_owned()]);
    assert!(StaticFlowLoader::new().list_a2a(Some("u1")).await.unwrap().is_empty());
}

#[tokio::test]
async fn knowledge_registry_ingests_rows_and_dedupes() {
    let store = Arc::new(nexura_vectorstores::InMemoryVectorStore::new());
    let emb = nexura_llm::ModelRegistry::with_builtins().init_embedding_model("fake:e", &nexura_llm::ProviderOptions::new()).unwrap();
    let kb = Arc::new(nexura_knowledge::KnowledgeBase::new(store, emb, Arc::new(nexura_knowledge::InMemoryFullTextIndex::new())));
    let reg = InMemoryKnowledgeRegistry::new();
    reg.insert(Some("u1"), "docs", kb);
    let row = |id: &str, t: &str| Data::from_map([("id".to_owned(), json!(id)), ("body".to_owned(), json!(t))].into_iter().collect());
    let cols = vec![KbColumnConfig { column_name: "body".into(), vectorize: true, identifier: false }, KbColumnConfig { column_name: "id".into(), vectorize: false, identifier: true }];
    let rep = reg.ingest(Some("u1"), "docs", vec![row("1", "alpha beta"), row("2", "gamma delta"), row("3", "alpha beta")], cols, 1000, false).await.unwrap();
    assert_eq!(rep.rows, 3);
    assert_eq!(rep.skipped_duplicates, 1);
    assert!(rep.chunks >= 2);
    let list = reg.list(Some("u1")).await.unwrap();
    assert_eq!(list[0].name, "docs");
    assert!(list[0].chunks >= 2);
    assert!(reg.list(Some("u2")).await.unwrap().is_empty());
    assert!(reg.get(Some("u2"), "docs").await.is_err());
}

#[tokio::test]
async fn model_override_resolves_through_the_registry() {
    let opts = BuiltinOptions::default().with_model_override("fake");
    let mut inputs = IndexMap::new();
    inputs.insert("model".to_owned(), FlowValue::Json(json!([{"name": "gpt-4o", "provider": "OpenAI"}])));
    let ctx = ComponentContext::standalone("Agent-1", inputs);
    assert_eq!(opts.model_override_for(&ctx).as_deref(), Some("fake"));
    // no api key needed: the stored OpenAI model resolves to the fake provider
    let m = crate::util::language_model(&ctx, &opts).unwrap();
    assert_eq!(m.model_id(), "gpt-4o");
    // the per-run override wins over the options
    let ctx2 = ComponentContext::standalone("Agent-1", IndexMap::new()).with_model_override("nope");
    assert!(crate::util::language_model(&ctx2, &opts).is_err());
    // without any override nothing is forced
    let plain = BuiltinOptions::default();
    assert!(plain.model_override_for(&ctx).is_none());
    assert!(plain.override_embeddings(&ctx, "x").is_none());
    assert!(opts.override_embeddings(&ctx, "").unwrap().is_ok());
}

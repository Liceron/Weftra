//! The shipped wiring (`host::builtin_state`): the built-in component catalog with the server's host
//! services. Sub-flows load only the calling user's flows; per-user dropdown refresh.
#![cfg(feature = "builtin-components")]

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::*;
use weftra_core::ComponentRegistry;
use weftra_server::ServerConfig;
use serde_json::{json, Value};

const ADMIN_PW: &str = "admin-password-1";

pub async fn builtin_app_with(f: impl FnOnce(&mut ServerConfig)) -> App {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("files"));
    cfg.auth.auto_login = Some(false);
    cfg.auth.superuser = "admin".into();
    cfg.auth.superuser_password = Some(ADMIN_PW.into());
    cfg.model_override = Some("fake".into());
    f(&mut cfg);
    let state = weftra_server::host::builtin_state(cfg).await.unwrap();
    App::from_state(state, dir)
}

pub struct Tok(pub String);

pub async fn login(a: &App, user: &str, pw: &str) -> Tok {
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/login")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!("username={user}&password={pw}")))
        .unwrap();
    let r = a.send(req).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    Tok(format!("Bearer {}", r.json()["access_token"].as_str().unwrap()))
}

pub async fn call(a: &App, t: &Tok, m: Method, uri: &str, body: Option<Value>) -> Resp {
    a.call_with(m, uri, body, &[("authorization", &t.0)]).await
}

pub async fn new_user(a: &App, admin: &Tok, name: &str) -> Tok {
    let r = call(a, admin, Method::POST, "/api/v1/users/", Some(json!({"username": name, "password": "pw-of-user"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    login(a, name, "pw-of-user").await
}

fn reg(a: &App) -> Arc<ComponentRegistry> {
    a.state.registry.clone()
}

fn echo_flow(r: &Arc<ComponentRegistry>) -> Value {
    Fb::new(r).node("ChatInput-1", "ChatInput").node("ChatOutput-1", "ChatOutput").edge("ChatInput-1", "message", "ChatOutput-1", "input_value").data()
}

fn run_flow_parent(r: &Arc<ComponentRegistry>, child: &str) -> Value {
    Fb::new(r)
        .node("ChatInput-1", "ChatInput")
        .node("RunFlow-1", "RunFlow")
        .val("RunFlow-1", "flow_name_selected", json!(child))
        .node("ChatOutput-1", "ChatOutput")
        .edge("ChatInput-1", "message", "RunFlow-1", "input_value")
        .edge("RunFlow-1", "run_outputs", "ChatOutput-1", "input_value")
        .data()
}

async fn create(a: &App, t: &Tok, name: &str, data: Value) -> String {
    let r = call(a, t, Method::POST, "/api/v1/flows/", Some(json!({"name": name, "data": data}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    r.json()["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn sub_flows_load_only_the_calling_users_flows() {
    let a = builtin_app_with(|_| {}).await;
    let admin = login(&a, "admin", ADMIN_PW).await;
    let alice = new_user(&a, &admin, "alice").await;
    let bob = new_user(&a, &admin, "bob").await;
    let r = reg(&a);
    create(&a, &alice, "child", echo_flow(&r)).await;
    let alice_parent = create(&a, &alice, "parent", run_flow_parent(&r, "child")).await;
    let bob_parent = create(&a, &bob, "parent", run_flow_parent(&r, "child")).await;

    let out = call(&a, &alice, Method::POST, &format!("/api/v1/run/{alice_parent}"), Some(json!({"input_value": "ping"}))).await;
    assert_eq!(out.status, StatusCode::OK, "{}", out.text());
    assert!(out.text().contains("ping"), "alice's parent ran alice's child: {}", out.text());

    let out = call(&a, &bob, Method::POST, &format!("/api/v1/run/{bob_parent}"), Some(json!({"input_value": "ping"}))).await;
    assert_ne!(out.status, StatusCode::OK, "bob cannot load alice's flow: {}", out.text());
    assert!(out.text().contains("not found"), "{}", out.text());

    // the FlowTool dropdown lists the caller's flows only
    let fe = r.frontend_node("FlowTool").unwrap();
    let body = json!({"type": "FlowTool", "frontend_node": fe, "field": "flow_name", "field_value": ""});
    let opts = call(&a, &alice, Method::POST, "/api/v1/custom_component/update", Some(body.clone())).await.json()["template"]["flow_name"]["options"].clone();
    assert!(opts.as_array().is_some_and(|o| o.contains(&json!("child"))), "{opts}");
    let opts = call(&a, &bob, Method::POST, "/api/v1/custom_component/update", Some(body)).await.json()["template"]["flow_name"]["options"].clone();
    assert!(!opts.as_array().is_some_and(|o| o.contains(&json!("child"))), "{opts}");
}

async fn upload(a: &App, t: &Tok, uri: &str, filename: &str, content: &[u8]) -> Resp {
    let boundary = "XBOUNDARYX";
    let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"{filename}\"\r\nContent-Type: text/plain\r\n\r\n").into_bytes();
    body.extend_from_slice(content);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = Request::builder().method(Method::POST).uri(uri).header("authorization", &t.0).header("content-type", format!("multipart/form-data; boundary={boundary}")).body(Body::from(body)).unwrap();
    a.send(req).await
}

async fn wait_run(a: &App, t: &Tok, kb: &str) -> Value {
    for _ in 0..200 {
        let runs = call(a, t, Method::GET, &format!("/api/v1/knowledge_bases/{kb}/runs"), None).await.json();
        if runs[0]["status"] != "in_progress" && !runs[0].is_null() {
            return runs[0].clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("ingestion of {kb} did not finish");
}

#[tokio::test]
async fn knowledge_bases_ingest_list_chunks_search_and_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("kb.sqlite");
    let cfg = |c: &mut ServerConfig| {
        c.database = weftra_server::DatabaseLocation::File(db.clone());
        c.secret_key = weftra_server::SecretKeySource::Passphrase("a-fixed-test-passphrase-of-some-length".into());
    };
    let (alice_id, text) = {
        let a = builtin_app_with(cfg).await;
        let admin = login(&a, "admin", ADMIN_PW).await;
        let alice = new_user(&a, &admin, "alice").await;
        let bob = new_user(&a, &admin, "bob").await;
        let body = json!({"name": "docs", "embedding_provider": "OpenAI", "embedding_model": "text-embedding-3-small", "chunk_size": 200, "chunk_overlap": 20});
        let r = call(&a, &alice, Method::POST, "/api/v1/knowledge_bases", Some(body.clone())).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
        assert_eq!(call(&a, &alice, Method::POST, "/api/v1/knowledge_bases", Some(body)).await.status, StatusCode::CONFLICT);
        let bad = call(&a, &alice, Method::POST, "/api/v1/knowledge_bases", Some(json!({"name": "no spaces", "embedding_provider": "OpenAI", "embedding_model": "m"}))).await;
        assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
        let text = "Rust ownership rules keep memory safe without a garbage collector. ".repeat(12) + "The borrow checker enforces aliasing rules at compile time.";
        let r = upload(&a, &alice, "/api/v1/knowledge_bases/docs/ingest", "notes.txt", text.as_bytes()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
        let run = wait_run(&a, &alice, "docs").await;
        assert_eq!(run["status"], "completed", "{run}");
        assert!(run["chunks_created"].as_u64().unwrap() > 1, "{run}");
        let info = call(&a, &alice, Method::GET, "/api/v1/knowledge_bases/docs", None).await.json();
        assert!(info["chunks"].as_i64().unwrap() > 1 && info["words"].as_i64().unwrap() > 50, "{info}");
        assert_eq!(info["status"], "ready");
        let chunks = call(&a, &alice, Method::GET, "/api/v1/knowledge_bases/docs/chunks?search=borrow&limit=10", None).await.json();
        assert!(chunks["total"].as_u64().unwrap() >= 1, "{chunks}");
        assert!(chunks["chunks"][0]["content"].as_str().unwrap().contains("borrow"));
        let detail = call(&a, &alice, Method::GET, &format!("/api/v1/knowledge_bases/docs/runs/{}", run["id"].as_str().unwrap()), None).await.json();
        assert_eq!(detail["items"][0]["display_name"], "notes.txt");
        // isolation
        assert_eq!(call(&a, &bob, Method::GET, "/api/v1/knowledge_bases/docs", None).await.status, StatusCode::NOT_FOUND);
        assert_eq!(call(&a, &bob, Method::GET, "/api/v1/knowledge_bases/docs/chunks", None).await.status, StatusCode::NOT_FOUND);
        assert_eq!(call(&a, &bob, Method::DELETE, "/api/v1/knowledge_bases/docs", None).await.status, StatusCode::NOT_FOUND);
        assert!(call(&a, &bob, Method::GET, "/api/v1/knowledge_bases", None).await.json().as_array().unwrap().is_empty());
        let alice_id = call(&a, &alice, Method::GET, "/api/v1/users/whoami", None).await.json()["id"].as_str().unwrap().to_owned();
        // preview does not store anything
        let r = upload(&a, &alice, "/api/v1/knowledge_bases/preview-chunks", "p.txt", text.as_bytes()).await;
        assert_eq!(r.json()["files"][0]["total_chunks"], 1, "default 1000-character chunks: {}", r.text());
        (alice_id, text)
    };
    // a new process rebuilds the index from the stored documents (embeddings come from the cache)
    let b = builtin_app_with(cfg).await;
    let handle = weftra_server::StateHandle::new();
    handle.bind(&b.state);
    let host = weftra_server::host::ServerHost::new(handle);
    use weftra_components::options::KnowledgeRegistry;
    let listed = KnowledgeRegistry::list(&host, Some(&alice_id)).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].chunks > 1);
    assert!(KnowledgeRegistry::list(&host, None).await.unwrap().is_empty(), "no user, no auto-login: nothing");
    let kb = KnowledgeRegistry::get(&host, Some(&alice_id), "docs").await.unwrap();
    let ws = weftra_components::options::kb_workspace(Some(&alice_id));
    let hits = kb.search(&nexura_knowledge::SearchRequest::new(ws, "docs", "borrow checker").with_top_k(3), &nexura_core::ExecutionContext::new()).await.unwrap();
    assert!(!hits.is_empty() && hits.iter().any(|h| text.contains(&h.text)));
    assert!(KnowledgeRegistry::get(&host, Some("someone-else"), "docs").await.is_err());
}

#[tokio::test]
async fn v2_workflow_files_reach_the_chat_input() {
    let a = builtin_app_with(|_| {}).await;
    let admin = login(&a, "admin", ADMIN_PW).await;
    let r = reg(&a);
    let fid = create(&a, &admin, "attach", echo_flow(&r)).await;
    let boundary = "XBOUNDARYX";
    let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n\r\n").into_bytes();
    body.extend_from_slice(b"attached text");
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = Request::builder().method(Method::POST).uri("/api/v2/files").header("authorization", &admin.0).header("content-type", format!("multipart/form-data; boundary={boundary}")).body(Body::from(body)).unwrap();
    let file_id = a.send(req).await.json()["id"].as_str().unwrap().to_owned();
    let r = call(&a, &admin, Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "input_value": "see file", "mode": "sync", "files": [file_id], "session_id": "f1"}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let msgs = call(&a, &admin, Method::GET, "/api/v1/monitor/messages?session_id=f1", None).await.json();
    let user = msgs.as_array().unwrap().iter().find(|m| m["files"].as_array().is_some_and(|f| !f.is_empty())).unwrap_or_else(|| panic!("{msgs} {}", r.text())).clone();
    let files = user["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{user}");
    // stored as `v2/<id>.<ext>`: the extension is kept so components can detect the file type
    assert!(files[0].as_str().unwrap().ends_with(&format!("{file_id}.txt")), "resolved to the stored file: {user}");
    let bad = call(&a, &admin, Method::POST, "/api/v2/workflows", Some(json!({"flow_id": fid, "input_value": "x", "mode": "sync", "files": ["not-a-file"]}))).await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn memory_bases_capture_flow_messages_after_the_threshold() {
    let a = builtin_app_with(|_| {}).await;
    let admin = login(&a, "admin", ADMIN_PW).await;
    let r = reg(&a);
    let fid = create(&a, &admin, "chat", echo_flow(&r)).await;
    let body = json!({"name": "chat memory", "flow_id": fid, "threshold": 2, "embedding_model": "text-embedding-3-small", "embedding_provider": "OpenAI"});
    let mb = call(&a, &admin, Method::POST, "/api/v1/memories", Some(body)).await;
    assert_eq!(mb.status, StatusCode::CREATED, "{}", mb.text());
    let mb = mb.json();
    let id = mb["id"].as_str().unwrap().to_owned();
    // the memory's own knowledge base is hidden from the KB list and managed through /memories
    assert!(call(&a, &admin, Method::GET, "/api/v1/knowledge_bases", None).await.json().as_array().unwrap().is_empty());
    let run = |text: &'static str| {
        let fid = fid.clone();
        let a = &a;
        let admin = &admin;
        async move { call(a, admin, Method::POST, &format!("/api/v1/run/{fid}"), Some(json!({"input_value": text, "session_id": "s1"}))).await.status }
    };
    assert_eq!(run("my favourite colour is teal").await, StatusCode::OK);
    let sessions = call(&a, &admin, Method::GET, &format!("/api/v1/memories/{id}/sessions"), None).await.json();
    let s1 = sessions["items"].as_array().unwrap().iter().find(|s| s["session_id"] == "s1").unwrap().clone();
    assert_eq!((s1["pending_count"].clone(), s1["total_processed"].clone()), (json!(1), json!(0)), "{sessions}");
    assert_eq!(run("and I live in Lisbon").await, StatusCode::OK);
    let mut s1 = Value::Null;
    for _ in 0..100 {
        let sessions = call(&a, &admin, Method::GET, &format!("/api/v1/memories/{id}/sessions"), None).await.json();
        s1 = sessions["items"].as_array().unwrap().iter().find(|s| s["session_id"] == "s1").unwrap().clone();
        if s1["total_processed"].as_i64().unwrap_or(0) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(s1["total_processed"].as_i64().unwrap() >= 2, "threshold reached: captured {s1}");
    let msgs = call(&a, &admin, Method::GET, &format!("/api/v1/memories/{id}/messages?session_id=s1"), None).await.json();
    assert!(msgs["items"][0]["ingested_at"].is_string(), "{msgs}");
    assert_eq!(call(&a, &admin, Method::GET, &format!("/api/v1/memories/{id}/mismatch"), None).await.json()["mismatch_detected"], false);
    // the MemoryBase host trait searches the captured messages, optionally per session
    let handle = weftra_server::StateHandle::new();
    handle.bind(&a.state);
    let host = weftra_server::host::ServerHost::new(handle);
    use weftra_components::options::MemoryBaseRegistry;
    let su = a.su().await;
    let found = MemoryBaseRegistry::search(&host, Some(&su), &id, "Lisbon", 2, Some("s1")).await.unwrap();
    assert!(found.iter().any(|d| d.get_text().contains("Lisbon")), "{found:?}");
    assert!(MemoryBaseRegistry::search(&host, Some(&su), &id, "Lisbon", 2, Some("other-session")).await.unwrap().is_empty());
    assert_eq!(MemoryBaseRegistry::list(&host, Some(&su), Some(&fid)).await.unwrap().len(), 1);
    // flush, regenerate, patch, delete
    let r = call(&a, &admin, Method::POST, &format!("/api/v1/memories/{id}/flush"), None).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let r = call(&a, &admin, Method::POST, &format!("/api/v1/memories/{id}/regenerate"), None).await;
    assert_eq!(r.json()["job_ids"].as_array().unwrap().len(), 1);
    let r = call(&a, &admin, Method::PATCH, &format!("/api/v1/memories/{id}"), Some(json!({"threshold": 5, "auto_capture": false}))).await;
    assert_eq!((r.json()["threshold"].clone(), r.json()["auto_capture"].clone()), (json!(5), json!(false)));
    let bob = new_user(&a, &admin, "bob").await;
    assert_eq!(call(&a, &bob, Method::GET, &format!("/api/v1/memories/{id}"), None).await.status, StatusCode::NOT_FOUND);
    let r = call(&a, &bob, Method::POST, "/api/v1/memories", Some(json!({"name": "steal", "flow_id": fid, "embedding_model": "m"}))).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "a memory base needs the caller's own flow");
    assert_eq!(call(&a, &admin, Method::DELETE, &format!("/api/v1/memories/{id}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(call(&a, &admin, Method::GET, &format!("/api/v1/memories/{id}"), None).await.status, StatusCode::NOT_FOUND);
    // deleting a flow removes its memory bases and traces
    let body = json!({"name": "second", "flow_id": fid, "threshold": 1, "embedding_model": "m", "embedding_provider": "OpenAI"});
    assert_eq!(call(&a, &admin, Method::POST, "/api/v1/memories", Some(body)).await.status, StatusCode::CREATED);
    assert_eq!(call(&a, &admin, Method::DELETE, &format!("/api/v1/flows/{fid}"), None).await.status, StatusCode::OK);
    assert_eq!(call(&a, &admin, Method::GET, "/api/v1/memories", None).await.json()["total"], 0);
    assert_eq!(call(&a, &admin, Method::GET, "/api/v1/monitor/traces", None).await.json()["total"], 0);
}

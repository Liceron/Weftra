//! End-to-end HTTP tests: the real router driven with `tower::ServiceExt::oneshot` over an in-memory
//! SQLite database and a registry of small test components (harness in `common/mod.rs`).

mod common;

use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{Method, Request, StatusCode};
use common::*;
use serde_json::{json, Value};
use tower::ServiceExt;

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn health_catalog_and_version() {
    let a = app().await;
    let r = a.get("/health").await;
    assert_eq!((r.status, r.json()["status"].clone()), (StatusCode::OK, json!("ok")));
    assert_eq!(a.get("/health_check").await.json()["db"], "ok");
    let all = a.get("/api/v1/all").await.json();
    assert_eq!(all["input_output"]["ChatInput"]["display_name"], "Chat Input");
    assert!(all["test"]["Echo"]["template"]["input_value"].is_object());
    assert_eq!(a.get("/api/v1/version").await.json()["package"], "weftra");
    let nf = a.get("/api/nope").await;
    assert_eq!(nf.status, StatusCode::NOT_FOUND);
    assert_eq!(nf.json()["detail"], "Not Found");
}

#[tokio::test]
async fn flows_crud_pagination_and_optimistic_concurrency() {
    let a = app().await;
    let r = a.post("/api/v1/flows/", json!({"name": "First", "description": "d", "data": {"nodes": [], "edges": []}, "tags": ["a"], "endpoint_name": "first"})).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let f = r.json();
    let id = f["id"].as_str().unwrap().to_owned();
    assert_eq!((f["access_type"].clone(), f["is_component"].clone(), f["mcp_enabled"].clone()), (json!("PRIVATE"), json!(false), json!(false)));
    assert!(f["folder_id"].is_string() && f["version_token"].is_string() && f["updated_at"].is_string());
    // the same name gets a suffix, the same endpoint conflicts
    assert_eq!(a.post("/api/v1/flows/", json!({"name": "First"})).await.json()["name"], "First (1)");
    assert_eq!(a.post("/api/v1/flows/", json!({"name": "X", "endpoint_name": "first"})).await.status, StatusCode::CONFLICT);
    assert_eq!(a.post("/api/v1/flows/", json!({"name": "X", "endpoint_name": "bad name"})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.post("/api/v1/flows/", json!({"name": "X", "data": [1]})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    for i in 0..4 {
        a.post("/api/v1/flows", json!({"name": format!("bulk{i}")})).await; // no trailing slash also routes
    }
    // list: plain array by default, Page with page/size, headers only without data
    let all = a.get("/api/v1/flows/").await.json();
    assert_eq!(all.as_array().unwrap().len(), 6);
    let page = a.get("/api/v1/flows/?page=2&size=4").await.json();
    assert_eq!((page["total"].clone(), page["page"].clone(), page["size"].clone(), page["pages"].clone()), (json!(6), json!(2), json!(4), json!(2)));
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    let headers = a.get("/api/v1/flows/?header_flows=true").await.json();
    assert!(headers[0].get("data").is_none() && headers[0]["name"].is_string());
    assert_eq!(a.get("/api/v1/flows/?search=bulk").await.json().as_array().unwrap().len(), 4);
    // get / patch
    assert_eq!(a.get(&format!("/api/v1/flows/{id}")).await.json()["tags"], json!(["a"]));
    assert_eq!(a.get("/api/v1/flows/nope").await.status, StatusCode::NOT_FOUND);
    let p = a.call(Method::PATCH, &format!("/api/v1/flows/{id}"), Some(json!({"name": "Renamed", "description": null, "mcp_enabled": true}))).await.json();
    assert_eq!((p["name"].clone(), p["description"].clone(), p["mcp_enabled"].clone()), (json!("Renamed"), Value::Null, json!(true)));
    assert_eq!(p["version_token"], f["version_token"], "name change keeps the version token");
    let stale = a.call_with(Method::PATCH, &format!("/api/v1/flows/{id}"), Some(json!({"data": {"nodes": [], "edges": []}})), &[("if-match", "stale")]).await;
    assert_eq!(stale.status, StatusCode::PRECONDITION_FAILED);
    let tok = p["version_token"].as_str().unwrap();
    let ok = a.call_with(Method::PATCH, &format!("/api/v1/flows/{id}"), Some(json!({"data": {"nodes": [], "edges": [], "viewport": {"x": 1, "y": 1, "zoom": 1}}})), &[("if-match", tok)]).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_ne!(ok.json()["version_token"], p["version_token"]);
    // batch create, batch delete, delete
    let b = a.post("/api/v1/flows/batch/", json!({"flows": [{"name": "B1"}, {"name": "B2"}]})).await;
    assert_eq!(b.status, StatusCode::CREATED);
    let ids: Vec<Value> = b.json().as_array().unwrap().iter().map(|f| f["id"].clone()).collect();
    let d = a.call(Method::DELETE, "/api/v1/flows/", Some(Value::Array(ids))).await;
    assert_eq!(d.json()["deleted"], 2);
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/flows/{id}"), None).await.status, StatusCode::OK);
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/flows/{id}"), None).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn projects_crud_and_moving_flows() {
    let a = app().await;
    let list = a.get("/api/v1/projects/").await.json();
    assert_eq!(list.as_array().unwrap().len(), 1, "default project exists");
    let default_id = list[0]["id"].as_str().unwrap().to_owned();
    let fid = a.flow("in default", json!({"nodes": [], "edges": []}), json!({})).await;
    let p = a.post("/api/v1/projects/", json!({"name": "Mine", "description": "d", "flows_list": [fid]})).await;
    assert_eq!(p.status, StatusCode::CREATED);
    let pid = p.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(a.post("/api/v1/folders/", json!({"name": "Mine"})).await.status, StatusCode::CONFLICT);
    let one = a.get(&format!("/api/v1/projects/{pid}")).await.json();
    assert_eq!(one["flows"][0]["id"].as_str(), Some(fid.as_str()));
    let paged = a.get(&format!("/api/v1/projects/{pid}?page=1&size=10")).await.json();
    assert_eq!((paged["folder"]["name"].clone(), paged["flows"]["total"].clone()), (json!("Mine"), json!(1)));
    let up = a.call(Method::PATCH, &format!("/api/v1/projects/{pid}"), Some(json!({"name": "Theirs"}))).await.json();
    assert_eq!(up["name"], "Theirs");
    let dl = a.get(&format!("/api/v1/projects/download/{pid}")).await;
    assert_eq!(dl.headers["content-type"], "application/x-zip-compressed");
    assert!(dl.headers["content-disposition"].to_str().unwrap().contains("_Theirs_flows.zip"));
    assert!(dl.body.starts_with(b"PK"));
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/projects/{default_id}"), None).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/projects/{pid}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(a.get(&format!("/api/v1/flows/{fid}")).await.status, StatusCode::NOT_FOUND, "flows go with their project");
}

#[tokio::test]
async fn import_langflow_style_json_and_export_round_trip() {
    let a = app().await;
    // hand-written Langflow-style export (envelope + graph with an unknown component and extra keys)
    let doc = json!({
        "id": "11111111-2222-3333-4444-555555555555", "name": "Imported chat", "description": "from a file", "is_component": false,
        "endpoint_name": "imported", "tags": ["starter"], "icon": "Bot", "mcp_enabled": true, "last_tested_version": "1.6.0",
        "data": {
            "nodes": [{"id": "ChatInput-abc12", "type": "genericNode", "position": {"x": 1.0, "y": 2.0},
                       "data": {"id": "ChatInput-abc12", "type": "ChatInput", "node": {"display_name": "Chat Input", "template": {}, "outputs": []}}}],
            "edges": [], "viewport": {"x": 0, "y": 0, "zoom": 1}
        }
    });
    let r = a.multipart("/api/v1/flows/upload/", "flow.json", doc.to_string().as_bytes()).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let created = r.json();
    let f = &created[0];
    assert_eq!((f["name"].clone(), f["endpoint_name"].clone(), f["icon"].clone(), f["mcp_enabled"].clone()), (json!("Imported chat"), json!("imported"), json!("Bot"), json!(true)));
    assert_ne!(f["id"], "11111111-2222-3333-4444-555555555555", "imports get a fresh id");
    assert_eq!(f["data"]["nodes"][0]["data"]["type"], "ChatInput");
    assert_eq!(f["data"]["nodes"][0]["position"]["x"], 1.0);
    // {flows: [...]} imports several; a name or endpoint clash does not fail the import
    let many = json!({"flows": [doc.clone(), doc.clone()]});
    let r = a.multipart("/api/v1/flows/upload/", "many.json", many.to_string().as_bytes()).await;
    let names: Vec<String> = r.json().as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_owned()).collect();
    assert_eq!(names, vec!["Imported chat (1)", "Imported chat (2)"]);
    // bare graph
    let bare = json!({"nodes": [], "edges": []});
    let r = a.multipart("/api/v1/flows/upload/", "bare.json", bare.to_string().as_bytes()).await;
    assert_eq!(r.json()[0]["name"], "Imported flow");
    assert_eq!(a.multipart("/api/v1/flows/upload/", "bad.json", b"{not json").await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.multipart("/api/v1/flows/upload/", "bad.json", b"[1]").await.status, StatusCode::UNPROCESSABLE_ENTITY);
    // export and import again
    let id = f["id"].as_str().unwrap();
    let dl = a.post("/api/v1/flows/download/", json!([id])).await;
    assert!(dl.headers["content-disposition"].to_str().unwrap().contains("Imported chat.json"));
    let exported = dl.json();
    assert_eq!(exported["data"], f["data"], "one flow downloads as its JSON document");
    let again = a.multipart("/api/v1/flows/upload/", "e.json", exported.to_string().as_bytes()).await;
    assert_eq!(again.json()[0]["data"], f["data"]);
}

#[tokio::test]
async fn run_sync_by_id_and_endpoint_name_with_validation() {
    let a = app().await;
    let id = a.flow("chat", pipeline(&a.reg, "Upper"), json!({"endpoint_name": "chat-ep"})).await;
    for target in [id.as_str(), "chat-ep"] {
        let r = a.post(&format!("/api/v1/run/{target}"), json!({"input_value": "hello", "session_id": "sess-1", "input_type": "chat", "output_type": "chat"})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
        let j = r.json();
        assert_eq!(j["session_id"], "sess-1");
        let rd = &j["outputs"][0]["outputs"][0];
        assert_eq!(rd["component_id"], "ChatOutput-1");
        assert_eq!(rd["messages"][0]["message"], "HELLO");
        assert_eq!(j["outputs"][0]["inputs"]["input_value"], "hello");
    }
    // empty body is allowed; the session defaults to the flow id
    let r = a.post(&format!("/api/v1/run/{id}"), json!({})).await;
    assert_eq!(r.json()["session_id"].as_str(), Some(id.as_str()));
    assert_eq!(a.post("/api/v1/run/missing", json!({})).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.post(&format!("/api/v1/run/{id}"), json!({"input_type": "nope"})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    // a flow without data cannot run
    let empty = a.flow("empty", Value::Null, json!({})).await;
    assert_eq!(a.post(&format!("/api/v1/run/{empty}"), json!({})).await.status, StatusCode::BAD_REQUEST);
    // a failing component surfaces as a 500 with the engine message
    let bad = Fb::new(&a.reg).node("ChatInput-1", "ChatInput").node("Mid-1", "Slow").node("ChatOutput-1", "ChatOutput").val("Mid-1", "ms", json!("nan")).edge("ChatInput-1", "message", "Mid-1", "input_value").edge("Mid-1", "out", "ChatOutput-1", "input_value").data();
    let bad_id = a.flow("unwired", bad, json!({})).await;
    let r = a.post(&format!("/api/v1/run/{bad_id}"), json!({"input_value": "x"})).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text());
    assert!(r.json()["detail"].is_string());
}

#[tokio::test]
async fn tweaks_override_template_values() {
    let a = app().await;
    let id = a.flow("greet", pipeline(&a.reg, "Greeter"), json!({})).await;
    let run = |tweaks: Value| {
        let a = &a;
        let id = id.clone();
        async move { a.post(&format!("/api/v1/run/{id}"), json!({"input_value": "bob", "tweaks": tweaks})).await.json()["outputs"][0]["outputs"][0]["messages"][0]["message"].clone() }
    };
    assert_eq!(run(json!({})).await, "Hello, bob");
    assert_eq!(run(json!({"Mid-1": {"greeting": "Yo"}})).await, "Yo, bob");
    // by display name too
    assert_eq!(run(json!({"Greeter": {"greeting": "Hey"}})).await, "Hey, bob");
    // the stored flow is not modified by tweaks
    assert_eq!(run(json!({})).await, "Hello, bob");
}

#[tokio::test]
async fn run_stream_emits_tokens_and_final_result() {
    let a = app().await;
    let id = a.flow("stream", pipeline(&a.reg, "Chatty"), json!({})).await;
    let r = a.post(&format!("/api/v1/run/{id}?stream=true"), json!({"input_value": "abc", "session_id": "st"})).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-type"], "text/event-stream");
    let ev = ndjson(&r.text());
    let n = names(&ev);
    assert_eq!(*n.last().unwrap(), "end");
    assert!(!n.contains(&"vertices_sorted"), "reduced event set");
    let tokens: String = ev.iter().filter(|e| e["event"] == "token").map(|e| e["data"]["chunk"].as_str().unwrap()).collect();
    assert_eq!(tokens, "abc");
    let first_add = n.iter().position(|e| *e == "add_message").unwrap();
    assert_eq!(ev[first_add]["data"]["sender"], "User");
    let end = ev.last().unwrap();
    assert_eq!((end["data"]["result"]["session_id"].clone(), end["data"]["result"]["message"].clone()), (json!("st"), json!("abc")));
    // an error before the first event still ends the stream with `error` then `end`
    let failing = a.flow("nodata", Value::Null, json!({})).await;
    assert_eq!(a.post(&format!("/api/v1/run/{failing}?stream=true"), json!({})).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn build_events_are_ndjson_in_engine_order() {
    let a = app().await;
    let id = a.flow("build", pipeline(&a.reg, "Upper"), json!({})).await;
    let r = a.post(&format!("/api/v1/build/{id}/flow"), json!({"inputs": {"input_value": "hi", "session": "b1"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let job = r.json()["job_id"].as_str().unwrap().to_owned();
    let ev = a.get(&format!("/api/v1/build/{job}/events")).await;
    assert_eq!(ev.headers["content-type"], "application/x-ndjson");
    let raw = ev.text();
    assert!(raw.ends_with("\n\n"), "each event is followed by a blank line");
    let events = ndjson(&raw);
    let n = names(&events);
    assert_eq!(n[0], "vertices_sorted");
    assert_eq!(n[1], "build_start");
    assert_eq!(events[1]["data"], json!({}));
    assert_eq!(*n.last().unwrap(), "end");
    assert!(events.last().unwrap()["data"]["build_duration"].is_number());
    assert_eq!(events[0]["data"]["ids"], json!(["ChatInput-1"]));
    for v in ["ChatInput-1", "Mid-1", "ChatOutput-1"] {
        let start = events.iter().position(|e| e["event"] == "build_start" && e["data"]["id"] == v).unwrap_or_else(|| panic!("no build_start for {v}"));
        let end = events.iter().position(|e| e["event"] == "end_vertex" && e["data"]["build_data"]["id"] == v).unwrap_or_else(|| panic!("no end_vertex for {v}"));
        assert!(start < end);
        assert_eq!(events[end]["data"]["build_data"]["valid"], true);
    }
    let order: Vec<&str> = events.iter().filter(|e| e["event"] == "end_vertex").map(|e| e["data"]["build_data"]["id"].as_str().unwrap()).collect();
    assert_eq!(order, vec!["ChatInput-1", "Mid-1", "ChatOutput-1"]);
    // the stream can be re-read, and polling drains from a cursor
    assert_eq!(ndjson(&a.get(&format!("/api/v1/build/{job}/events")).await.text()).len(), events.len());
    let polled = a.get(&format!("/api/v1/build/{job}/events?event_delivery=polling")).await.text();
    assert_eq!(polled.lines().count(), events.len());
    assert!(a.get(&format!("/api/v1/build/{job}/events?event_delivery=polling")).await.text().is_empty());
    // build logs were stored
    let builds = a.get(&format!("/api/v1/monitor/builds?flow_id={id}")).await.json();
    assert_eq!(builds["vertex_builds"]["Mid-1"][0]["valid"], true);
    let tx = a.get(&format!("/api/v1/monitor/transactions?flow_id={id}")).await.json();
    assert_eq!(tx["total"], 3);
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/monitor/builds?flow_id={id}"), None).await.status, StatusCode::NO_CONTENT);
    assert!(a.get(&format!("/api/v1/monitor/builds?flow_id={id}")).await.json()["vertex_builds"].as_object().unwrap().is_empty());
    assert_eq!(a.get("/api/v1/build/unknown/events").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn build_direct_delivery_streams_in_the_post_response() {
    let a = app().await;
    let id = a.flow("direct", pipeline(&a.reg, "Upper"), json!({})).await;
    let r = a.post(&format!("/api/v1/build/{id}/flow?event_delivery=direct"), json!({"inputs": {"input_value": "hi"}})).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.headers.contains_key("x-job-id"));
    let n = names(&ndjson(&r.text())).into_iter().map(str::to_owned).collect::<Vec<_>>();
    assert_eq!(n.first().map(String::as_str), Some("vertices_sorted"));
    assert_eq!(n.last().map(String::as_str), Some("end"));
    // invalid graphs fail before any event: the job still reports error + end
    let bad = a
        .flow("cyc", Fb::new(&a.reg).node("ChatInput-1", "ChatInput").node("ChatInput-2", "ChatInput").data(), json!({}))
        .await;
    let j = a.post(&format!("/api/v1/build/{bad}/flow"), json!({})).await.json()["job_id"].as_str().unwrap().to_owned();
    let ev = ndjson(&a.get(&format!("/api/v1/build/{j}/events")).await.text());
    assert_eq!(names(&ev), vec!["error", "end"]);
}

#[tokio::test]
async fn build_can_be_cancelled() {
    let a = app().await;
    let data = Fb::new(&a.reg).node("ChatInput-1", "ChatInput").node("Mid-1", "Slow").node("ChatOutput-1", "ChatOutput")
        .val("Mid-1", "ms", json!(30_000))
        .edge("ChatInput-1", "message", "Mid-1", "input_value")
        .edge("Mid-1", "out", "ChatOutput-1", "input_value")
        .data();
    let id = a.flow("slow", data, json!({})).await;
    let job = a.post(&format!("/api/v1/build/{id}/flow"), json!({"inputs": {"input_value": "x"}})).await.json()["job_id"].as_str().unwrap().to_owned();
    let reader = {
        let router = a.router.clone();
        let uri = format!("/api/v1/build/{job}/events");
        tokio::spawn(async move {
            let r = router.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
            String::from_utf8(to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap()
        })
    };
    let state = a.state.clone();
    let jid = job.clone();
    wait_for("the first event", || {
        let (state, jid) = (state.clone(), jid.clone());
        async move { state.jobs.get(&jid).is_some_and(|j| !j.log.is_empty()) }
    })
    .await;
    let c = a.post(&format!("/api/v1/build/{job}/cancel"), json!({})).await;
    assert_eq!(c.json(), json!({"success": true, "message": "Job cancelled successfully"}));
    let body = tokio::time::timeout(Duration::from_secs(10), reader).await.expect("stream ends after cancel").unwrap();
    let events = ndjson(&body);
    assert_eq!(*names(&events).last().unwrap(), "end");
    assert!(events.last().unwrap()["data"].get("build_duration").is_none(), "cancelled builds end without a duration");
    assert!(!events.iter().any(|e| e["event"] == "end_vertex" && e["data"]["build_data"]["id"] == "ChatOutput-1"));
    // a second cancel reports that the job is over
    assert_eq!(a.post(&format!("/api/v1/build/{job}/cancel"), json!({})).await.json()["success"], false);
    assert_eq!(a.post("/api/v1/build/nope/cancel", json!({})).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn webhook_runs_in_the_background_with_the_body_as_payload() {
    let a = app().await;
    let data = Fb::new(&a.reg).node("Webhook-1", "Webhook").node("ChatOutput-1", "ChatOutput").edge("Webhook-1", "out", "ChatOutput-1", "input_value").data();
    let id = a.flow("hook", data, json!({"webhook": true, "endpoint_name": "hook"})).await;
    let req = Request::builder().method(Method::POST).uri("/api/v1/webhook/hook").body(Body::from(r#"{"event":"push"}"#)).unwrap();
    let r = a.send(req).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    assert_eq!(r.json(), json!({"message": "Task started in the background", "status": "in progress"}));
    let (app_ref, fid) = (&a, id.clone());
    wait_for("the webhook run's message", || { let fid = fid.clone(); async move { !app_ref.get(&format!("/api/v1/monitor/messages?flow_id={fid}")).await.json().as_array().unwrap().is_empty() } }).await;
    let msgs = a.get(&format!("/api/v1/monitor/messages?flow_id={id}")).await.json();
    assert_eq!(msgs[0]["text"], r#"{"event":"push"}"#);
    assert_eq!(msgs[0]["session_id"].as_str(), Some(id.as_str()));
    let empty = a.send(Request::builder().method(Method::POST).uri("/api/v1/webhook/hook").body(Body::empty()).unwrap()).await;
    assert_eq!(empty.status, StatusCode::BAD_REQUEST);
    let missing = a.send(Request::builder().method(Method::POST).uri("/api/v1/webhook/zzz").body(Body::from("x")).unwrap()).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn variables_are_encrypted_and_credentials_never_returned() {
    let a = app().await;
    let c = a.post("/api/v1/variables/", json!({"name": "MY_KEY", "value": "super-secret-value", "type": "Credential", "default_fields": ["api_key"]})).await;
    assert_eq!(c.status, StatusCode::CREATED);
    let cj = c.json();
    assert_eq!((cj["type"].clone(), cj["value"].clone(), cj["has_value"].clone(), cj["default_fields"].clone()), (json!("Credential"), Value::Null, json!(true), json!(["api_key"])));
    assert!(!c.text().contains("super-secret-value"));
    let g = a.post("/api/v1/variables", json!({"name": "CITY", "value": "Paris"})).await;
    assert_eq!(g.json()["value"], "Paris", "generic variables are readable");
    let list = a.get("/api/v1/variables/").await;
    assert!(!list.text().contains("super-secret-value"));
    assert_eq!(list.json().as_array().unwrap().len(), 2);
    // stored as AES-GCM ciphertext
    let su = a.su().await;
    let row = a.state.store.get_variable_by_name(&su, "MY_KEY").await.unwrap().unwrap();
    assert_ne!(row.value, "super-secret-value");
    assert!(!row.value.contains("secret"));
    assert_eq!(a.state.crypto.decrypt(&row.value).unwrap(), "super-secret-value");
    assert!(!a.state.store.get_variable_by_name(&su, "CITY").await.unwrap().unwrap().value.contains("Paris"));
    assert_eq!(a.post("/api/v1/variables/", json!({"name": "MY_KEY", "value": "x"})).await.status, StatusCode::CONFLICT);
    assert_eq!(a.post("/api/v1/variables/", json!({"name": "T", "value": "x", "type": "Other"})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.post("/api/v1/variables/", json!({"name": " ", "value": "x"})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    // a flow field with load_from_db resolves the decrypted value at run time
    let data = Fb::new(&a.reg).node("SecretUser-1", "SecretUser").val("SecretUser-1", "api_key", json!("MY_KEY")).load_from_db("SecretUser-1", "api_key").data();
    let fid = a.flow("secret", data, json!({})).await;
    let run = a.post(&format!("/api/v1/run/{fid}"), json!({"output_component": "SecretUser-1", "input_type": "any", "output_type": "any"})).await;
    assert_eq!(run.status, StatusCode::OK, "{}", run.text());
    assert_eq!(run.json()["outputs"][0]["outputs"][0]["results"]["out"]["text"], "len=18");
    assert!(!run.text().contains("super-secret-value"));
    // patch: value is re-encrypted, still not echoed; type switch to Generic exposes the value
    let id = cj["id"].as_str().unwrap();
    let p = a.call(Method::PATCH, &format!("/api/v1/variables/{id}"), Some(json!({"value": "rotated"}))).await.json();
    assert_eq!(p["value"], Value::Null);
    assert_eq!(a.state.crypto.decrypt(&a.state.store.get_variable(&su, id).await.unwrap().unwrap().value).unwrap(), "rotated");
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/variables/{id}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/variables/{id}"), None).await.status, StatusCode::NOT_FOUND);
    // global-variable headers override per request without touching the database
    let data = Fb::new(&a.reg).node("SecretUser-1", "SecretUser").val("SecretUser-1", "api_key", json!("PER_REQUEST")).load_from_db("SecretUser-1", "api_key").data();
    let fid = a.flow("secret2", data, json!({})).await;
    let r = a
        .call_with(Method::POST, &format!("/api/v1/run/{fid}"), Some(json!({"output_component": "SecretUser-1", "input_type": "any", "output_type": "any"})), &[("x-langflow-global-var-per_request", "12345")])
        .await;
    assert_eq!(r.json()["outputs"][0]["outputs"][0]["results"]["out"]["text"], "len=5");
}

#[tokio::test]
async fn api_keys_are_enforced_on_execution_endpoints_when_enabled() {
    let a = app_with(|c| c.auth_enabled = true).await;
    let fid = a.flow("secured", pipeline(&a.reg, "Upper"), json!({"mcp_enabled": true})).await;
    let run = |key: Option<&str>, query: &str| {
        let mut b = Request::builder().method(Method::POST).uri(format!("/api/v1/run/{fid}{query}")).header("content-type", "application/json");
        if let Some(k) = key {
            b = b.header("x-api-key", k);
        }
        b.body(Body::from(json!({"input_value": "x"}).to_string())).unwrap()
    };
    assert_eq!(a.send(run(None, "")).await.status, StatusCode::FORBIDDEN);
    assert_eq!(a.send(run(Some("sk-wrong"), "")).await.status, StatusCode::FORBIDDEN);
    // management endpoints stay open in single-user mode; the key is shown once
    let created = a.post("/api/v1/api_key/", json!({"name": "ci"})).await;
    assert_eq!(created.status, StatusCode::CREATED);
    let key = created.json()["api_key"].as_str().unwrap().to_owned();
    assert!(key.starts_with("sk-"));
    let listed = a.get("/api/v1/api_key/").await;
    assert!(!listed.text().contains(&key), "the full key is never listed");
    let lj = listed.json();
    assert_eq!(lj["total_count"], 1);
    assert!(lj["api_keys"][0]["api_key"].as_str().unwrap().starts_with("sk-..."));
    let stored = a.state.store.list_api_keys(&a.su().await).await.unwrap();
    assert_ne!(stored[0].key_hash, key);
    assert_eq!(stored[0].key_hash, weftra_server::auth::hash_key(&key));
    assert_eq!(a.send(run(Some(&key), "")).await.status, StatusCode::OK);
    assert_eq!(a.send(run(None, &format!("?x-api-key={key}"))).await.status, StatusCode::OK);
    assert_eq!(a.send(run(None, "?x-api-key=sk-nope")).await.status, StatusCode::FORBIDDEN);
    assert_eq!(a.get("/api/v1/api_key/").await.json()["api_keys"][0]["total_uses"], 2);
    // the other execution surfaces are protected too
    let wh = Request::builder().method(Method::POST).uri(format!("/api/v1/webhook/{fid}")).body(Body::from("x")).unwrap();
    assert_eq!(a.send(wh).await.status, StatusCode::FORBIDDEN);
    assert_eq!(a.post("/api/v2/workflows", json!({"flow_id": fid})).await.status, StatusCode::FORBIDDEN);
    assert_eq!(a.post("/api/v1/mcp/streamable", json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})).await.status, StatusCode::FORBIDDEN);
    let ok = a.call_with(Method::POST, "/api/v1/mcp/streamable", Some(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})), &[("x-api-key", &key)]).await;
    assert_eq!(ok.status, StatusCode::OK);
    // revoking the key closes the door again
    let kid = lj["api_keys"][0]["id"].as_str().unwrap();
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/api_key/{kid}"), None).await.status, StatusCode::OK);
    assert_eq!(a.send(run(Some(&key), "")).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn webhook_auth_can_be_enabled_independently() {
    let a = app_with(|c| c.webhook_auth = Some(true)).await;
    let data = Fb::new(&a.reg).node("Webhook-1", "Webhook").node("ChatOutput-1", "ChatOutput").edge("Webhook-1", "out", "ChatOutput-1", "input_value").data();
    let id = a.flow("hook", data, json!({})).await;
    let wh = Request::builder().method(Method::POST).uri(format!("/api/v1/webhook/{id}")).body(Body::from("x")).unwrap();
    assert_eq!(a.send(wh).await.status, StatusCode::FORBIDDEN);
    // /run is not covered by webhook_auth alone
    assert_ne!(a.post(&format!("/api/v1/run/{id}"), json!({})).await.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn files_v2_upload_list_download_delete() {
    let a = app().await;
    let r = a.multipart("/api/v2/files", "notes.txt", b"hello file").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let f = r.json();
    assert_eq!((f["name"].clone(), f["size"].clone(), f["provider"].clone()), (json!("notes.txt"), json!(10), json!("local")));
    let id = f["id"].as_str().unwrap().to_owned();
    let dup = a.multipart("/api/v2/files/", "notes.txt", b"second").await.json();
    assert_eq!(dup["name"], "notes (1).txt");
    let list = a.get("/api/v2/files").await.json();
    assert_eq!(list.as_array().unwrap().len(), 2);
    let dl = a.get(&format!("/api/v2/files/{id}")).await;
    assert_eq!(dl.body, b"hello file");
    assert!(dl.headers["content-disposition"].to_str().unwrap().contains("notes.txt"));
    assert_eq!(dl.headers["x-content-type-options"], "nosniff");
    // path traversal in the client file name is reduced to the base name and never leaves the files dir
    let t = a.multipart("/api/v2/files", "../../escape.txt", b"x").await.json();
    assert_eq!(t["name"], "escape.txt");
    assert!(!a.dir.path().join("escape.txt").exists());
    assert_eq!(a.multipart("/api/v2/files", "..", b"x").await.status, StatusCode::UNPROCESSABLE_ENTITY);
    let ren = a.call(Method::PUT, &format!("/api/v2/files/{id}?name=renamed.txt"), None).await;
    assert_eq!(ren.json()["name"], "renamed.txt");
    assert_eq!(a.call(Method::DELETE, &format!("/api/v2/files/{id}"), None).await.status, StatusCode::OK);
    assert_eq!(a.get(&format!("/api/v2/files/{id}")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.call(Method::DELETE, "/api/v2/files", None).await.json()["deleted"], 2);
    assert!(a.get("/api/v2/files").await.json().as_array().unwrap().is_empty());
    // no multipart file part
    let req = Request::builder().method(Method::POST).uri("/api/v2/files").header("content-type", "multipart/form-data; boundary=B").body(Body::from("--B--\r\n")).unwrap();
    assert_eq!(a.send(req).await.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn files_v1_are_stored_per_flow() {
    let a = app().await;
    let fid = a.flow("with files", json!({"nodes": [], "edges": []}), json!({})).await;
    let up = a.multipart(&format!("/api/v1/files/upload/{fid}"), "data.csv", b"a,b\n1,2\n").await;
    assert_eq!(up.status, StatusCode::CREATED);
    assert_eq!(up.json()["file_path"], format!("{fid}/data.csv"));
    assert_eq!(a.get(&format!("/api/v1/files/list/{fid}")).await.json()["files"], json!(["data.csv"]));
    assert_eq!(a.get(&format!("/api/v1/files/download/{fid}/data.csv")).await.body, b"a,b\n1,2\n");
    assert_eq!(a.get(&format!("/api/v1/files/download/{fid}/..%2F..%2Fsecret")).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.get(&format!("/api/v1/files/images/{fid}/data.csv")).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.multipart("/api/v1/files/upload/not-a-uuid", "x", b"x").await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.multipart("/api/v1/files/upload/00000000-0000-4000-8000-000000000000", "x", b"x").await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/files/delete/{fid}/data.csv"), None).await.status, StatusCode::OK);
    assert_eq!(a.get(&format!("/api/v1/files/download/{fid}/data.csv")).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn messages_are_persisted_per_session_and_manageable() {
    let a = app().await;
    let id = a.flow("history", pipeline(&a.reg, "Upper"), json!({})).await;
    for (input, session) in [("one", "alpha"), ("two", "alpha"), ("three", "beta")] {
        let r = a.post(&format!("/api/v1/run/{id}"), json!({"input_value": input, "session_id": session})).await;
        assert_eq!(r.status, StatusCode::OK);
    }
    let alpha = a.get("/api/v1/monitor/messages?session_id=alpha").await.json();
    let texts: Vec<(&str, &str)> = alpha.as_array().unwrap().iter().map(|m| (m["sender"].as_str().unwrap(), m["text"].as_str().unwrap())).collect();
    assert_eq!(texts, vec![("User", "one"), ("Machine", "ONE"), ("User", "two"), ("Machine", "TWO")]);
    let m0 = &alpha[0];
    assert_eq!((m0["flow_id"].clone(), m0["session_id"].clone(), m0["sender_name"].clone()), (json!(id), json!("alpha"), json!("User")));
    assert_eq!(m0["properties"]["state"], "complete");
    assert_eq!(a.get("/api/v1/monitor/messages?session_id=beta&sender=Machine").await.json()[0]["text"], "THREE");
    assert_eq!(a.get(&format!("/api/v1/monitor/messages?flow_id={id}")).await.json().as_array().unwrap().len(), 6);
    let desc = a.get("/api/v1/monitor/messages?session_id=alpha&order=DESC&limit=1").await.json();
    assert_eq!(desc[0]["text"], "TWO");
    assert_eq!(a.get("/api/v1/monitor/messages/sessions").await.json(), json!(["alpha", "beta"]));
    // edit, rename a session, delete by id and by session
    let mid = m0["id"].as_str().unwrap();
    let e = a.call(Method::PUT, &format!("/api/v1/monitor/messages/{mid}"), Some(json!({"text": "edited"}))).await.json();
    assert_eq!((e["text"].clone(), e["edit"].clone()), (json!("edited"), json!(true)));
    let renamed = a.call(Method::PATCH, "/api/v1/monitor/messages/session/beta?new_session_id=gamma", None).await.json();
    assert_eq!(renamed.as_array().unwrap().len(), 2);
    assert_eq!(a.call(Method::DELETE, "/api/v1/monitor/messages", Some(json!([mid]))).await.json()["deleted"], 1);
    assert_eq!(a.call(Method::DELETE, "/api/v1/monitor/messages/session/alpha", None).await.json()["deleted"], 3);
    assert_eq!(a.get("/api/v1/monitor/messages/sessions").await.json(), json!(["gamma"]));
}

#[tokio::test]
async fn streamed_messages_are_stored_once_with_the_final_text() {
    let a = app().await;
    let id = a.flow("tokens", pipeline(&a.reg, "Chatty"), json!({})).await;
    a.post(&format!("/api/v1/run/{id}"), json!({"input_value": "xyz", "session_id": "tk"})).await;
    let msgs = a.get("/api/v1/monitor/messages?session_id=tk").await.json();
    let machine: Vec<&Value> = msgs.as_array().unwrap().iter().filter(|m| m["sender"] == "Machine").collect();
    assert_eq!(machine.len(), 2, "the streamed message and the chat output");
    assert!(machine.iter().all(|m| m["text"] == "xyz" && m["properties"]["state"] == "complete"));
}

async fn mcp(a: &App, body: Value) -> Resp {
    a.post("/api/v1/mcp/streamable", body).await
}

#[tokio::test]
async fn mcp_lists_and_calls_flows_marked_mcp_enabled() {
    let a = app().await;
    let shouting = a.flow("Shout It", pipeline(&a.reg, "Upper"), json!({"mcp_enabled": true, "description": "Uppercases text"})).await;
    a.flow("Hidden", pipeline(&a.reg, "Echo"), json!({})).await;
    let init = mcp(&a, json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}})).await.json();
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert!(init["result"]["capabilities"]["tools"].is_object());
    assert_eq!(init["result"]["serverInfo"]["name"], "weftra");
    assert_eq!(mcp(&a, json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"protocolVersion": "1999-01-01"}})).await.json()["result"]["protocolVersion"], "2025-06-18");
    // notifications get 202 and no body
    let n = mcp(&a, json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    assert_eq!((n.status, n.body.len()), (StatusCode::ACCEPTED, 0));
    assert_eq!(mcp(&a, json!({"jsonrpc": "2.0", "id": 3, "method": "ping"})).await.json()["result"], json!({}));
    let list = mcp(&a, json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"})).await.json();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1, "only MCP-enabled flows are exposed");
    assert_eq!(tools[0]["name"], "shout_it");
    assert!(tools[0]["description"].as_str().unwrap().starts_with(&format!("{shouting}: Uppercases text")));
    assert_eq!(tools[0]["inputSchema"]["type"], "object");
    assert_eq!(tools[0]["inputSchema"]["properties"]["input_value"]["type"], "string");
    assert!(tools[0]["inputSchema"]["properties"]["session_id"].is_object());
    let call = mcp(&a, json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "shout_it", "arguments": {"input_value": "hi there"}}})).await.json();
    assert_eq!(call["result"]["isError"], false);
    assert_eq!(call["result"]["content"][0], json!({"type": "text", "text": "HI THERE"}));
    // unknown tool / method / params, bad JSON, batches
    assert_eq!(mcp(&a, json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "nope"}})).await.json()["error"]["code"], -32602);
    assert_eq!(mcp(&a, json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {}})).await.json()["error"]["code"], -32602);
    assert_eq!(mcp(&a, json!({"jsonrpc": "2.0", "id": 8, "method": "resources/list"})).await.json()["error"]["code"], -32601);
    let bad_arg = mcp(&a, json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "shout_it", "arguments": {"bogus": 1}}})).await.json();
    assert_eq!(bad_arg["result"]["isError"], true);
    let raw = a.send(Request::builder().method(Method::POST).uri("/api/v1/mcp/streamable").header("content-type", "application/json").body(Body::from("{oops")).unwrap()).await;
    assert_eq!((raw.status, raw.json()["error"]["code"].clone()), (StatusCode::BAD_REQUEST, json!(-32700)));
    let batch = mcp(&a, json!([{"jsonrpc": "2.0", "id": 10, "method": "ping"}, {"jsonrpc": "2.0", "method": "notifications/initialized"}])).await.json();
    assert_eq!(batch.as_array().unwrap().len(), 1);
    assert_eq!(mcp(&a, json!({"jsonrpc": "1.0", "id": 11, "method": "ping"})).await.json()["error"]["code"], -32600);
    assert_eq!(a.get("/api/v1/mcp/streamable").await.status, StatusCode::METHOD_NOT_ALLOWED);
    // tool names are de-duplicated and the call resolves through the same map; action_name overrides the flow name
    a.flow("Shout-It", pipeline(&a.reg, "Echo"), json!({"mcp_enabled": true})).await;
    a.flow("Other", pipeline(&a.reg, "Greeter"), json!({"mcp_enabled": true, "action_name": "greet me", "action_description": "Says hello"})).await;
    let list = mcp(&a, json!({"jsonrpc": "2.0", "id": 12, "method": "tools/list"})).await.json();
    let mut tool_names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    tool_names.sort_unstable();
    assert_eq!(tool_names, vec!["greet_me", "shout_it", "shout_it_2"]);
    let g = mcp(&a, json!({"jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": {"name": "greet_me", "arguments": {"input_value": "ann"}}})).await.json();
    assert_eq!(g["result"]["content"][0]["text"], "Hello, ann");
}

#[tokio::test]
async fn workflows_sync_returns_the_execution_response() {
    let a = app().await;
    let id = a.flow("wf", pipeline(&a.reg, "Upper"), json!({})).await;
    let r = a.post("/api/v2/workflows", json!({"flow_id": id, "input_value": "hey", "session_id": "w1"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let j = r.json();
    assert_eq!((j["status"].clone(), j["object"].clone(), j["has_errors"].clone(), j["session_id"].clone()), (json!("completed"), json!("response"), json!(false), json!("w1")));
    assert_eq!(j["output"], json!({"reason": "single", "text": "HEY", "source": "ChatOutput-1"}));
    assert_eq!(j["outputs"]["ChatOutput-1"]["content"], "HEY");
    assert_eq!(j["outputs"]["ChatOutput-1"]["display_name"], "Chat Output");
    assert_eq!(a.post("/api/v2/workflows", json!({"flow_id": id, "bogus": 1})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.post("/api/v2/workflows", json!({"flow_id": id, "mode": "nope"})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.post("/api/v2/workflows", json!({"flow_id": "00000000-0000-4000-8000-000000000000"})).await.status, StatusCode::NOT_FOUND);
    // a failing run is reported in the body
    let failing = Fb::new(&a.reg).node("ChatInput-1", "ChatInput").node("Mid-1", "Slow").node("ChatOutput-1", "ChatOutput")
        .val("Mid-1", "ms", json!("not a number"))
        .edge("ChatInput-1", "message", "Mid-1", "input_value")
        .edge("Mid-1", "out", "ChatOutput-1", "input_value")
        .data();
    let fid = a.flow("failing", failing, json!({})).await;
    let r = a.post("/api/v2/workflows", json!({"flow_id": fid, "input_value": "x"})).await.json();
    assert_eq!((r["status"].clone(), r["has_errors"].clone(), r["output"]["reason"].clone()), (json!("failed"), json!(true), json!("failed")));
    assert!(r["errors"][0]["error"].is_string());
    // globals are validated
    let big = "x".repeat(64 * 1024 + 1);
    assert_eq!(a.post("/api/v2/workflows", json!({"flow_id": id, "globals": {"K": big}})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn workflows_stream_langflow_sse_and_agui() {
    let a = app().await;
    let id = a.flow("wf", pipeline(&a.reg, "Chatty"), json!({})).await;
    let r = a.post("/api/v2/workflows", json!({"flow_id": id, "input_value": "ab", "mode": "stream"})).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-type"], "text/event-stream");
    let text = r.text();
    let frames: Vec<&str> = text.split("\n\n").filter(|s| !s.is_empty()).collect();
    for (i, f) in frames.iter().enumerate() {
        let mut lines = f.lines();
        assert_eq!(lines.next().unwrap(), format!("id: {}", i + 1));
        assert!(lines.next().unwrap().starts_with("data: {"));
    }
    let events: Vec<Value> = frames.iter().map(|f| serde_json::from_str(f.lines().nth(1).unwrap().trim_start_matches("data: ")).unwrap()).collect();
    assert_eq!(events[0]["event"], "vertices_sorted");
    assert_eq!(events.last().unwrap()["event"], "end");
    // AG-UI
    let r = a.post("/api/v2/workflows", json!({"flow_id": id, "input_value": "ab", "mode": "stream", "stream_protocol": "agui", "session_id": "thread-9"})).await;
    let text = r.text();
    let agui: Vec<Value> = text.split("\n\n").filter(|s| !s.is_empty()).map(|f| serde_json::from_str(f.lines().nth(1).unwrap().trim_start_matches("data: ")).unwrap()).collect();
    let types: Vec<&str> = agui.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types[0], "RUN_STARTED");
    assert_eq!(agui[0]["threadId"], "thread-9");
    assert_eq!(*types.last().unwrap(), "RUN_FINISHED");
    assert_eq!(types.iter().filter(|t| **t == "RUN_FINISHED").count(), 1);
    assert!(types.contains(&"TEXT_MESSAGE_START") && types.contains(&"TEXT_MESSAGE_CONTENT") && types.contains(&"TEXT_MESSAGE_END"));
    let delta: String = agui.iter().filter(|e| e["type"] == "TEXT_MESSAGE_CONTENT").map(|e| e["delta"].as_str().unwrap()).collect();
    assert!(delta.contains("ab"), "{delta}");
    // graph state is opt-in
    assert!(!types.contains(&"STATE_SNAPSHOT"));
    let r = a.post("/api/v2/workflows", json!({"flow_id": id, "input_value": "ab", "mode": "stream", "stream_protocol": "agui", "expose_graph_state": true})).await;
    assert!(r.text().contains("STATE_SNAPSHOT") && r.text().contains("STEP_STARTED"));
    // unknown protocol
    let bad = a.post("/api/v2/workflows", json!({"flow_id": id, "mode": "stream", "stream_protocol": "xml"})).await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(bad.json()["detail"]["code"], "UNKNOWN_STREAM_PROTOCOL");
    assert_eq!(bad.json()["detail"]["available"], json!(["langflow", "agui"]));
}

#[tokio::test]
async fn workflows_background_status_events_and_stop() {
    let a = app().await;
    let id = a.flow("bg", pipeline(&a.reg, "Upper"), json!({})).await;
    let r = a.post("/api/v2/workflows", json!({"flow_id": id, "input_value": "bg", "mode": "background", "idempotency_key": "k1"})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    let j = r.json();
    assert_eq!((j["object"].clone(), j["flow_id"].as_str()), (json!("job"), Some(id.as_str())));
    let job = j["job_id"].as_str().unwrap().to_owned();
    assert_eq!(j["links"]["events"], format!("/api/v2/workflows/{job}/events"));
    let again = a.post("/api/v2/workflows", json!({"flow_id": id, "mode": "background", "idempotency_key": "k1"})).await.json();
    assert_eq!(again["job_id"], j["job_id"], "idempotency key returns the same job");
    let (app_ref, jid) = (&a, job.clone());
    wait_for("the job to complete", || { let jid = jid.clone(); async move { app_ref.get(&format!("/api/v2/workflows?job_id={jid}")).await.json()["status"] == "completed" } }).await;
    let status = a.get(&format!("/api/v2/workflows?job_id={job}")).await.json();
    assert_eq!(status["output"]["text"], "BG");
    assert_eq!(status["job_id"].as_str(), Some(job.as_str()));
    let ev = a.get(&format!("/api/v2/workflows/{job}/events")).await.text();
    assert!(ev.starts_with("id: 1\ndata: {"));
    assert!(ev.contains("\"event\":\"end\""));
    assert_eq!(a.get("/api/v2/workflows").await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.get("/api/v2/workflows?job_id=nope").await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.post("/api/v2/workflows/stop", json!({"job_id": "nope"})).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.post("/api/v2/workflows/stop", json!({"job_id": job})).await.json()["message"], "Job already finished");
    assert_eq!(a.get("/api/v2/workflows/pending").await.json()["jobs"], json!([]));
    // stopping a running job
    let slow = Fb::new(&a.reg).node("ChatInput-1", "ChatInput").node("Mid-1", "Slow").node("ChatOutput-1", "ChatOutput")
        .val("Mid-1", "ms", json!(30_000))
        .edge("ChatInput-1", "message", "Mid-1", "input_value")
        .edge("Mid-1", "out", "ChatOutput-1", "input_value")
        .data();
    let sid = a.flow("slow", slow, json!({})).await;
    let sj = a.post("/api/v2/workflows", json!({"flow_id": sid, "input_value": "x", "mode": "background"})).await.json()["job_id"].as_str().unwrap().to_owned();
    let (app_ref, sj2) = (&a, sj.clone());
    wait_for("the slow job to be pending", || { let sj2 = sj2.clone(); async move { app_ref.get("/api/v2/workflows/pending").await.json()["jobs"].as_array().is_some_and(|j| j.iter().any(|x| x["job_id"] == json!(sj2))) } }).await;
    assert_eq!(a.post("/api/v2/workflows/stop", json!({"job_id": sj})).await.json()["message"], "Job cancelled successfully");
    let (app_ref, sj3) = (&a, sj.clone());
    wait_for("the slow job to be cancelled", || { let sj3 = sj3.clone(); async move { app_ref.get(&format!("/api/v2/workflows?job_id={sj3}")).await.json()["status"] == "cancelled" } }).await;
}

#[tokio::test]
async fn static_ui_is_served_with_spa_fallback_and_api_keeps_priority() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), "<html>nexura ui</html>").unwrap();
    std::fs::create_dir_all(dir.path().join("assets")).unwrap();
    std::fs::write(dir.path().join("assets/app.js"), "console.log(1)").unwrap();
    let p = dir.path().to_path_buf();
    let a = app_with(move |c| c.static_dir = Some(p)).await;
    assert!(a.get("/").await.text().contains("nexura ui"));
    let spa = a.get("/flow/abc/edit").await;
    assert_eq!(spa.status, StatusCode::OK);
    assert!(spa.text().contains("nexura ui"));
    // the shareable playground is a client route too, and needs no session
    let shared = a.get("/playground/0b5c6f2e-6a7d-4d2b-9a43-3f1d2e8c9b10").await;
    assert_eq!(shared.status, StatusCode::OK);
    assert!(shared.text().contains("nexura ui"));
    assert_eq!(a.get("/assets/app.js").await.text(), "console.log(1)");
    assert_eq!(a.get("/health").await.json()["status"], "ok");
    assert_eq!(a.get("/api/v1/nonexistent").await.status, StatusCode::NOT_FOUND);
    // without a build there is simply no UI
    let b = app().await;
    assert_eq!(b.get("/").await.status, StatusCode::NOT_FOUND);
    let missing = tempfile::tempdir().unwrap();
    let m = missing.path().to_path_buf();
    assert_eq!(app_with(move |c| c.static_dir = Some(m)).await.get("/").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn cors_is_off_by_default_and_configurable() {
    let preflight = |origin: &str| Request::builder().method(Method::OPTIONS).uri("/api/v1/flows/").header("origin", origin).header("access-control-request-method", "POST").body(Body::empty()).unwrap();
    let a = app().await;
    assert!(!a.send(preflight("http://evil.example")).await.headers.contains_key("access-control-allow-origin"));
    let b = app_with(|c| c.cors_origins = vec!["http://localhost:3000".into()]).await;
    let ok = b.send(preflight("http://localhost:3000")).await;
    assert_eq!(ok.headers["access-control-allow-origin"], "http://localhost:3000");
    assert!(!b.send(preflight("http://evil.example")).await.headers.contains_key("access-control-allow-origin"));
    let c = app_with(|c| c.cors_origins = vec!["*".into()]).await;
    assert_eq!(c.send(preflight("http://anything")).await.headers["access-control-allow-origin"], "*");
}

#[tokio::test]
async fn serve_refuses_network_binds_and_serves_on_loopback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("files"));
    cfg.host = "0.0.0.0".into();
    let err = weftra_server::serve(cfg.clone(), registry()).await.unwrap_err();
    assert!(err.to_string().contains("--allow-network"), "{err}");
    cfg.host = "127.0.0.1".into();
    let state = AppState::new(cfg, registry()).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(weftra_server::serve_listener(listener, state, async {
        let _ = stopped.await;
    }));
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    assert!(out.contains("\"status\":\"ok\""));
    let _ = stop.send(());
    tokio::time::timeout(Duration::from_secs(5), server).await.expect("graceful shutdown").unwrap().unwrap();
}

#[tokio::test]
async fn router_builds_without_route_conflicts() {
    // axum panics at construction time on overlapping routes
    let _ = app().await.router;
}

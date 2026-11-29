//! User MCP server configs, files batch routes and other per-user service APIs.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use nexura_core::http::{MockResponse, MockTransport};
use serde_json::{json, Value};

#[tokio::test]
async fn mcp_server_configs_are_encrypted_redacted_and_probed() {
    let a = app_with(|c| c.allow_mcp_stdio = true).await;
    let r = a.post("/api/v2/mcp/servers/search", json!({"url": "https://mcp.example.com/mcp", "headers": {"Authorization": "Bearer t0ken-secret"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["headers"]["Authorization"], "********");
    assert_eq!(a.post("/api/v2/mcp/servers/search", json!({"url": "https://x"})).await.status, StatusCode::CONFLICT);
    assert_eq!(a.post("/api/v2/mcp/servers/other", json!({"name": "different", "url": "https://x"})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    let shown = a.get("/api/v2/mcp/servers/search").await;
    assert!(!shown.text().contains("t0ken-secret"));
    // stored encrypted
    let row = a.state.store.get_mcp_server(&a.su().await, "search").await.unwrap().unwrap();
    assert!(!row.config.contains("t0ken-secret") && !row.config.contains("mcp.example.com"));
    // PATCH keeps the masked secret and merges the rest
    let r = a.call(Method::PATCH, "/api/v2/mcp/servers/search", Some(json!({"headers": {"Authorization": "********", "X-Extra": "1"}}))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["url"], "https://mcp.example.com/mcp");
    assert_eq!(a.get("/api/v2/mcp/servers").await.json(), json!([{"name": "search", "mode": null, "toolsCount": null}]));

    // action_count contacts the server through the injected transport
    let mock = MockTransport::new();
    mock.push(MockResponse::text(404, "not found"))
        .push(MockResponse::json(200, json!({"jsonrpc": "2.0", "id": 2, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "s", "version": "1"}}})).with_header("Mcp-Session-Id", "sess-1"))
        .push(MockResponse::text(202, ""))
        .push(MockResponse::json(200, json!({"jsonrpc": "2.0", "id": 3, "result": {"tools": [{"name": "a", "inputSchema": {"type": "object"}}, {"name": "b", "inputSchema": {"type": "object"}}]}})))
        .push(MockResponse::text(200, ""));
    a.state.set_http_transport(mock.clone().arc());
    let list = a.get("/api/v2/mcp/servers?action_count=true").await.json();
    assert_eq!(list[0]["toolsCount"], 2, "{list}");
    assert_eq!(list[0]["mode"], "Streamable_HTTP");
    let reqs = mock.requests();
    assert!(reqs.iter().all(|r| r.url == "https://mcp.example.com/mcp"));
    assert_eq!(reqs[1].header_value("authorization"), Some("Bearer t0ken-secret"), "the real secret is sent upstream");

    // private destinations are refused by the policy
    a.post("/api/v2/mcp/servers/local", json!({"url": "http://127.0.0.1:9000/mcp"})).await;
    let list = a.get("/api/v2/mcp/servers?action_count=true").await.json();
    let local = list.as_array().unwrap().iter().find(|s| s["name"] == "local").unwrap().clone();
    assert!(local["error"].as_str().unwrap().contains("private"), "{local}");

    // stdio needs --allow-mcp-stdio and a superuser (auto-login runs as the superuser here)
    let r = a.post("/api/v2/mcp/servers/fs", json!({"command": "uvx", "args": ["mcp-server-fs"], "env": {"TOKEN": "abc"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let b = app().await;
    assert_eq!(b.post("/api/v2/mcp/servers/fs", json!({"command": "uvx"})).await.status, StatusCode::FORBIDDEN);

    assert_eq!(a.call(Method::DELETE, "/api/v2/mcp/servers/search", None).await.status, StatusCode::OK);
    assert_eq!(a.get("/api/v2/mcp/servers/search").await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.call(Method::DELETE, "/api/v2/mcp/servers/search", None).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn files_batch_download_and_delete() {
    let a = app().await;
    let mut ids = vec![];
    for (n, c) in [("a.txt", "alpha"), ("b.txt", "beta"), ("c.txt", "gamma")] {
        let r = a.multipart("/api/v2/files", n, c.as_bytes()).await;
        assert_eq!(r.status, StatusCode::CREATED);
        ids.push(r.json()["id"].as_str().unwrap().to_owned());
    }
    let r = a.post("/api/v2/files/batch/", json!([ids[0], ids[1]])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.headers["content-type"], "application/zip");
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(r.body.clone())).unwrap();
    assert_eq!(zip.len(), 2);
    let mut names: Vec<String> = (0..2).map(|i| zip.by_index(i).unwrap().name().to_owned()).collect();
    names.sort();
    assert_eq!(names, vec!["a.txt", "b.txt"]);
    assert_eq!(a.post("/api/v2/files/batch/", json!(["nope"])).await.status, StatusCode::NOT_FOUND);
    let r = a.call(Method::DELETE, "/api/v2/files/batch/", Some(json!([ids[0], ids[2]]))).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let left: Vec<Value> = a.get("/api/v2/files").await.json().as_array().unwrap().clone();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["name"], "b.txt");
}

#[tokio::test]
async fn profile_pictures_are_listed_and_served_without_credentials() {
    let a = app_with(|c| {
        c.auth.auto_login = Some(false);
        c.auth.superuser_password = Some("a-password-1".into());
    })
    .await;
    let list = a.get("/api/v1/files/profile_pictures/list").await.json();
    let first = list["files"][0].as_str().unwrap().to_owned();
    let r = a.get(&format!("/api/v1/files/profile_pictures/{first}")).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.headers["content-type"], "image/svg+xml");
    assert!(r.text().starts_with("<svg"));
    assert_eq!(a.get("/api/v1/files/profile_pictures/People/../../etc").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn responses_endpoint_runs_flows_in_openai_shape() {
    let a = app().await;
    let fid = a.flow("echo", pipeline(&a.reg, "Echo"), json!({})).await;
    let r = a.post("/api/v1/responses", json!({"model": fid, "input": "hello there"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let v = r.json();
    assert_eq!(v["object"], "response");
    assert_eq!(v["status"], "completed");
    assert_eq!(v["output"][0]["content"][0], json!({"type": "output_text", "text": "hello there", "annotations": []}));
    assert_eq!(v["previous_response_id"], Value::Null);
    let rid = v["id"].as_str().unwrap().to_owned();
    // the follow-up continues the same session
    let r = a.post("/api/v1/responses", json!({"model": fid, "input": "again", "previous_response_id": rid})).await.json();
    assert_eq!((r["id"].as_str(), r["previous_response_id"].as_str()), (Some(rid.as_str()), Some(rid.as_str())));
    let msgs = a.get(&format!("/api/v1/monitor/messages?session_id={rid}")).await.json();
    assert_eq!(msgs.as_array().unwrap().len(), 4, "{msgs}");
    // OpenAI-style errors
    let e = a.post("/api/v1/responses", json!({"model": fid, "input": "x", "tools": [{"type": "web_search"}]})).await;
    assert_eq!(e.status, StatusCode::BAD_REQUEST);
    assert_eq!(e.json()["error"]["code"], "tools_not_supported");
    let e = a.post("/api/v1/responses", json!({"model": "no-such-flow", "input": "x"})).await;
    assert_eq!((e.status, e.json()["error"]["code"].clone()), (StatusCode::NOT_FOUND, json!("flow_not_found")));
    let no_out = a.flow("no output", Fb::new(&a.reg).node("ChatInput-1", "ChatInput").data(), json!({})).await;
    assert_eq!(a.post("/api/v1/responses", json!({"model": no_out, "input": "x"})).await.status, StatusCode::BAD_REQUEST);
    // streaming: token deltas, a final chunk, response.completed, [DONE]
    let chatty = a.flow("chatty", pipeline(&a.reg, "Chatty"), json!({})).await;
    let s = a.post("/api/v1/responses", json!({"model": chatty, "input": "abc", "stream": true})).await.text();
    let frames: Vec<&str> = s.split("\n\n").filter(|f| !f.trim().is_empty()).collect();
    let deltas: String = frames
        .iter()
        .filter_map(|f| f.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<Value>(d).ok())
        .filter_map(|v| v["delta"]["content"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(deltas, "abc", "{s}");
    assert!(s.contains("\"finish_reason\":\"stop\""));
    assert!(s.contains("event: response.completed\n"));
    assert!(s.trim_end().ends_with("data: [DONE]"));
}

async fn rpc(a: &App, fid: &str, method: &str, params: Value) -> Value {
    let r = a.post(&format!("/api/v1/a2a/{fid}/jsonrpc"), json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r.json()
}

fn user_msg(text: &str, task: Option<&str>) -> Value {
    let mut m = json!({"role": "user", "parts": [{"kind": "text", "text": text}], "messageId": uuid_like(text)});
    if let Some(t) = task {
        m["taskId"] = json!(t);
    }
    json!({"message": m})
}

fn uuid_like(seed: &str) -> String {
    format!("m-{}-{}", seed.len(), seed.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>())
}

#[tokio::test]
async fn a2a_agents_cards_message_send_tasks_and_human_input() {
    let a = app().await;
    let fid = a.flow("helper", pipeline(&a.reg, "Upper"), json!({"description": "Shouts back"})).await;
    // not enabled yet: nothing is exposed
    assert_eq!(a.get(&format!("/api/v1/a2a/{fid}/.well-known/agent-card.json")).await.status, StatusCode::NOT_FOUND);
    a.call(Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"a2a_enabled": true, "a2a_card_overrides": {"version": "2.0.0"}}))).await;
    let agents = a.get("/api/v1/a2a/agents").await.json();
    assert_eq!(agents[0]["flow_id"], json!(fid));
    let card = a.get(&format!("/api/v1/a2a/{fid}/.well-known/agent-card.json")).await.json();
    assert_eq!(card["name"], "helper");
    assert_eq!(card["version"], "2.0.0", "overrides win");
    assert_eq!(card["capabilities"]["streaming"], true);
    assert_eq!(card["skills"][0]["id"], json!(fid));
    assert!(card["url"].as_str().unwrap().ends_with(&format!("/api/v1/a2a/{fid}/jsonrpc")));

    let v = rpc(&a, &fid, "message/send", user_msg("hello agent", None)).await;
    let task = v["result"].clone();
    assert_eq!(task["kind"], "task", "{v}");
    assert_eq!(task["status"]["state"], "completed", "{v}");
    assert_eq!(task["artifacts"][0]["parts"][0]["text"], "HELLO AGENT");
    let got = rpc(&a, &fid, "tasks/get", json!({"id": task["id"]})).await;
    assert_eq!(got["result"]["status"]["state"], "completed");
    assert_eq!(rpc(&a, &fid, "tasks/get", json!({"id": "nope"})).await["error"]["code"], -32001);
    assert_eq!(rpc(&a, &fid, "tasks/cancel", json!({"id": task["id"]})).await["error"]["code"], -32002);
    // the session is the contextId
    let msgs = a.get(&format!("/api/v1/monitor/messages?session_id={}", task["contextId"].as_str().unwrap())).await.json();
    assert_eq!(msgs.as_array().unwrap().len(), 2);

    // streaming
    let r = a.post(&format!("/api/v1/a2a/{fid}/jsonrpc"), json!({"jsonrpc": "2.0", "id": 8, "method": "message/stream", "params": user_msg("stream me", None)})).await;
    let events: Vec<Value> = r.text().split("\n\n").filter_map(|f| f.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect();
    let kinds: Vec<&str> = events.iter().map(|e| e["result"]["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["task", "status-update", "artifact-update", "status-update"], "{events:?}");
    assert_eq!(events[3]["result"]["final"], true);

    // human input: the task waits for input, a follow-up message picks the action
    let gid = a.flow("gated agent", gated(&a.reg, false), json!({"a2a_enabled": true})).await;
    let v = rpc(&a, &gid, "message/send", user_msg("ship it", None)).await;
    let t = v["result"].clone();
    assert_eq!(t["status"]["state"], "input-required", "{v}");
    assert_eq!(t["status"]["message"]["parts"][0]["text"], "approve ship it?");
    let tid = t["id"].as_str().unwrap().to_owned();
    let bad = rpc(&a, &gid, "message/send", user_msg("maybe", Some(&tid))).await;
    assert_eq!(bad["error"]["code"], -32602, "{bad}");
    let v = rpc(&a, &gid, "message/send", user_msg("approve", Some(&tid))).await;
    assert_eq!(v["result"]["status"]["state"], "completed", "{v}");
    assert_eq!(v["result"]["artifacts"][0]["parts"][0]["text"], "approve: ship it");
}

#[tokio::test]
async fn runs_are_traced_with_one_span_per_vertex() {
    let a = app().await;
    let fid = a.flow("traced", pipeline(&a.reg, "Upper"), json!({})).await;
    assert_eq!(a.post(&format!("/api/v1/run/{fid}"), json!({"input_value": "hey", "session_id": "s9"})).await.status, StatusCode::OK);
    let mut list = Value::Null;
    for _ in 0..100 {
        list = a.get(&format!("/api/v1/monitor/traces?flow_id={fid}")).await.json();
        if list["traces"][0]["status"] == "ok" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(list["total"], 1, "{list}");
    let t = &list["traces"][0];
    assert_eq!((t["name"].as_str(), t["sessionId"].as_str(), t["status"].as_str()), (Some("traced"), Some("s9"), Some("ok")), "{t}");
    assert_eq!(t["output"]["text"], "HEY");
    assert_eq!(t["input"]["input_value"], "hey");
    let id = t["id"].as_str().unwrap().to_owned();
    let full = a.get(&format!("/api/v1/monitor/traces/{id}")).await.json();
    let spans = full["spans"].as_array().unwrap();
    assert_eq!(spans.len(), 3, "{full}");
    assert!(spans.iter().all(|s| s["status"] == "ok" && s["type"].is_string()));
    assert!(spans.iter().any(|s| s["name"].as_str().unwrap().contains("Mid-1")));
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/monitor/traces/{id}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(a.get(&format!("/api/v1/monitor/traces/{id}")).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.get("/api/v1/monitor/traces?flow_id=00000000-0000-0000-0000-000000000000").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn public_workflows_and_shared_playground_messages() {
    let a = app().await;
    let fid = a.flow("public chat", pipeline(&a.reg, "Echo"), json!({})).await;
    let r = a.post("/api/v2/workflows/public", json!({"flow_id": fid, "input_value": "anon"})).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "private flows are not public");
    a.call(Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"access_type": "PUBLIC"}))).await;
    let r = a.post("/api/v2/workflows/public", json!({"flow_id": fid, "input_value": "anon hello"})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let names: Vec<String> = sse_data(&r.text()).iter().map(|e| e["event"].as_str().unwrap().to_owned()).collect();
    assert!(names.contains(&"output".to_owned()) && names.last().map(String::as_str) == Some("end"), "{names:?}");
    let cookie = r.headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    assert!(cookie.starts_with("client_id="));
    assert_eq!(a.post("/api/v2/workflows/public", json!({"flow_id": fid, "mode": "sync"})).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    let get = |uri: String, c: Option<String>| {
        let a = &a;
        async move {
            match c {
                Some(c) => a.call_with(Method::GET, &uri, None, &[("cookie", &c)]).await,
                None => a.get(&uri).await,
            }
        }
    };
    let sessions = get(format!("/api/v1/monitor/messages/shared/sessions?flow_id={fid}"), Some(cookie.clone())).await.json();
    assert_eq!(sessions, json!([fid]), "the client sees its own session, without the prefix");
    let msgs = get(format!("/api/v1/monitor/messages/shared?flow_id={fid}&session_id={fid}"), Some(cookie.clone())).await.json();
    assert_eq!(msgs.as_array().unwrap().len(), 2, "{msgs}");
    assert_eq!(msgs[0]["session_id"], json!(fid));
    assert_eq!(get(format!("/api/v1/monitor/messages/shared/sessions?flow_id={fid}"), None).await.status, StatusCode::NOT_FOUND);
    let other = get(format!("/api/v1/monitor/messages/shared/sessions?flow_id={fid}"), Some("client_id=0b5c6f2e-6a7d-4d2b-9a43-3f1d2e8c9b10".into())).await.json();
    assert_eq!(other, json!([]), "another client sees nothing");
    let chosen = get(format!("/api/v1/monitor/messages/shared/sessions?flow_id={fid}"), Some("client_id=customer".into())).await;
    assert_eq!(chosen.status, StatusCode::NOT_FOUND, "only server-issued (UUID) client ids are accepted");
    let r = a.call_with(Method::DELETE, &format!("/api/v1/monitor/messages/shared/session/{fid}?flow_id={fid}"), None, &[("cookie", &cookie)]).await;
    assert_eq!(r.json()["deleted"], 2);
}

#[tokio::test]
async fn streamable_http_mcp_sessions() {
    let a = app().await;
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}});
    let r = a.post("/api/v1/mcp/streamable", init).await;
    assert_eq!(r.status, StatusCode::OK);
    let sid = r.headers["mcp-session-id"].to_str().unwrap().to_owned();
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
    let r = a.call_with(Method::POST, "/api/v1/mcp/streamable", Some(list.clone()), &[("mcp-session-id", &sid)]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.json()["result"]["tools"].is_array());
    assert_eq!(a.call_with(Method::POST, "/api/v1/mcp/streamable", Some(list.clone()), &[("mcp-session-id", "bogus")]).await.status, StatusCode::NOT_FOUND);
    assert_eq!(a.get("/api/v1/mcp/streamable").await.status, StatusCode::METHOD_NOT_ALLOWED, "no SSE without a session");
    assert_eq!(a.call_with(Method::DELETE, "/api/v1/mcp/streamable", None, &[("mcp-session-id", &sid)]).await.status, StatusCode::OK);
    assert_eq!(a.call_with(Method::POST, "/api/v1/mcp/streamable", Some(list), &[("mcp-session-id", &sid)]).await.status, StatusCode::NOT_FOUND);
}

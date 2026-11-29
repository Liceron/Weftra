//! Spec 10 phase B server features: durable v2 jobs, the `output` event, `default_fields`, versions,
//! ZIP import/export, starters, monitor additions, public builds, webhook events, MCP SSE.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use weftra_server::model::JobRow;
use weftra_server::{AppState, DatabaseLocation, ServerConfig};
use serde_json::{json, Value};

/// `(id, {"event", "data"})` of every SSE frame.
fn sse(text: &str) -> Vec<(u64, Value)> {
    text.split("\n\n")
        .filter(|f| !f.trim().is_empty())
        .map(|f| {
            let mut lines = f.lines();
            let id = lines.next().unwrap().trim_start_matches("id: ").parse().unwrap();
            let data = serde_json::from_str(lines.next().unwrap().trim_start_matches("data: ")).unwrap();
            (id, data)
        })
        .collect()
}

async fn file_app(dir: &tempfile::TempDir) -> App {
    let mut cfg = ServerConfig::in_memory(dir.path().join("files"));
    cfg.database = DatabaseLocation::File(dir.path().join("db.sqlite"));
    cfg.secret_key = weftra_server::SecretKeySource::Passphrase("a-fixed-test-passphrase-of-some-length".into());
    let state = AppState::new(cfg, registry()).await.unwrap();
    App::from_state(state, tempfile::tempdir().unwrap())
}

#[tokio::test]
async fn background_jobs_survive_a_restart_and_events_replay_from_last_event_id() {
    let dir = tempfile::tempdir().unwrap();
    let (job, fid) = {
        let a = file_app(&dir).await;
        let fid = a.flow("durable", pipeline(&a.reg, "Upper"), json!({})).await;
        let r = a.post("/api/v2/workflows", json!({"flow_id": fid, "input_value": "persist me", "mode": "background", "idempotency_key": "once"})).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text());
        let job = r.json()["job_id"].as_str().unwrap().to_owned();
        let su = a.su().await;
        let (st, j) = (a.state.clone(), job.clone());
        wait_for("the job row to be final", || {
            let (st, j, su) = (st.clone(), j.clone(), su.clone());
            async move { st.store.get_job(&su, &j).await.unwrap().is_some_and(|r| r.status == "completed" && r.result.is_some()) }
        })
        .await;
        (job, fid)
    };
    // a new process on the same database
    let b = file_app(&dir).await;
    let status = b.get(&format!("/api/v2/workflows?job_id={job}")).await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.text());
    let sj = status.json();
    assert_eq!((sj["status"].clone(), sj["output"]["text"].clone(), sj["flow_id"].clone()), (json!("completed"), json!("PERSIST ME"), json!(fid)));
    assert_eq!(sj["outputs"]["ChatOutput-1"]["content"], "PERSIST ME");
    let all = sse(&b.get(&format!("/api/v2/workflows/{job}/events")).await.text());
    let names: Vec<&str> = all.iter().map(|(_, e)| e["event"].as_str().unwrap()).collect();
    assert_eq!(names.first(), Some(&"vertices_sorted"));
    assert_eq!(names.last(), Some(&"end"));
    assert!(names.contains(&"output") && !names.contains(&"token"), "{names:?}");
    let ids: Vec<u64> = all.iter().map(|(i, _)| *i).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    let out = all.iter().find(|(_, e)| e["event"] == "output").unwrap();
    assert_eq!(out.1["data"]["component_id"], "ChatOutput-1");
    // replay after an id: header and query
    let mid = ids[ids.len() / 2];
    let tail = sse(&b.call_with(Method::GET, &format!("/api/v2/workflows/{job}/events"), None, &[("last-event-id", &mid.to_string())]).await.text());
    assert!(tail.iter().all(|(i, _)| *i > mid) && !tail.is_empty());
    assert_eq!(sse(&b.get(&format!("/api/v2/workflows/{job}/events?last_event_id={mid}")).await.text()).len(), tail.len());
    // the idempotency key still returns the same job, stop reports it finished
    let again = b.post("/api/v2/workflows", json!({"flow_id": fid, "mode": "background", "idempotency_key": "once"})).await.json();
    assert_eq!(again["job_id"], json!(job));
    assert_eq!(b.post("/api/v2/workflows/stop", json!({"job_id": job})).await.json()["message"], "Job already finished");
}

#[tokio::test]
async fn jobs_left_running_are_failed_with_worker_lost_on_startup() {
    let dir = tempfile::tempdir().unwrap();
    let a = file_app(&dir).await;
    let su = a.su().await;
    let row = JobRow {
        job_id: "orphan-1".into(),
        flow_id: "f".into(),
        user_id: su.clone(),
        status: "in_progress".into(),
        kind: "workflow".into(),
        created_timestamp: "2026-01-01T00:00:00.000Z".into(),
        finished_timestamp: None,
        dedupe_key: None,
        job_metadata: Some(json!({"session_id": "s"})),
        result: None,
        error: None,
        checkpoint: None,
        resume_state: None,
    };
    a.state.store.create_job(&row).await.unwrap();
    drop(a);
    let b = file_app(&dir).await;
    let s = b.get("/api/v2/workflows?job_id=orphan-1").await.json();
    assert_eq!((s["status"].clone(), s["has_errors"].clone()), (json!("failed"), json!(true)));
    assert_eq!(s["errors"][0]["details"]["type"], "worker_lost");
    assert_eq!(s["session_id"], "s");
}

#[tokio::test]
async fn the_langflow_stream_carries_output_events_and_v1_streams_do_not() {
    let a = app().await;
    let id = a.flow("out", pipeline(&a.reg, "Chatty"), json!({})).await;
    let r = a.post("/api/v2/workflows", json!({"flow_id": id, "input_value": "ab", "mode": "stream"})).await;
    let frames = sse(&r.text());
    let ids: Vec<u64> = frames.iter().map(|(i, _)| *i).collect();
    assert_eq!(ids, (1..=ids.len() as u64).collect::<Vec<_>>(), "ids stay consecutive");
    let outputs: Vec<&Value> = frames.iter().filter(|(_, e)| e["event"] == "output").map(|(_, e)| &e["data"]).collect();
    assert_eq!(outputs.len(), 1, "only the output component reports without expose_graph_state");
    let o = outputs[0];
    assert_eq!((o["component_id"].clone(), o["type"].clone(), o["status"].clone(), o["display_name"].clone()), (json!("ChatOutput-1"), json!("message"), json!("completed"), json!("Chat Output")));
    assert_eq!(o["content"], "ab");
    assert_eq!(o["metadata"]["component_type"], "ChatOutput");
    let end_vertex = frames.iter().position(|(_, e)| e["event"] == "end_vertex" && e["data"]["build_data"]["id"] == "ChatOutput-1").unwrap();
    assert_eq!(frames[end_vertex + 1].1["event"], "output", "right after its end_vertex");
    // AG-UI emits none; v1 build NDJSON and /run stream are unchanged
    assert!(!a.post("/api/v2/workflows", json!({"flow_id": id, "input_value": "ab", "mode": "stream", "stream_protocol": "agui"})).await.text().contains("\"output\""));
    let job = a.post(&format!("/api/v1/build/{id}/flow"), json!({"inputs": {"input_value": "x"}})).await.json()["job_id"].as_str().unwrap().to_owned();
    assert!(!names(&ndjson(&a.get(&format!("/api/v1/build/{job}/events")).await.text())).contains(&"output"));
    // expose_graph_state: every terminal vertex
    let two = Fb::new(&a.reg).node("ChatInput-1", "ChatInput").node("Echo-1", "Echo").edge("ChatInput-1", "message", "Echo-1", "input_value").data();
    let tid = a.flow("dangling", two, json!({})).await;
    let quiet = sse(&a.post("/api/v2/workflows", json!({"flow_id": tid, "input_value": "z", "mode": "stream"})).await.text());
    assert!(!quiet.iter().any(|(_, e)| e["event"] == "output"));
    let loud = sse(&a.post("/api/v2/workflows", json!({"flow_id": tid, "input_value": "z", "mode": "stream", "expose_graph_state": true})).await.text());
    let o = loud.iter().find(|(_, e)| e["event"] == "output").unwrap();
    assert_eq!((o.1["data"]["component_id"].clone(), o.1["data"]["type"].clone()), (json!("Echo-1"), json!("message")));
}

#[tokio::test]
async fn default_fields_fill_empty_fields_at_run_time_without_touching_the_flow() {
    let a = app().await;
    a.post("/api/v1/variables/", json!({"name": "OPENAI_KEY", "value": "sk-1234567", "type": "Credential", "default_fields": ["Key"]})).await;
    // Langflow's rule: only fields not already bound with load_from_db (SecretStr defaults to bound)
    let mut data = Fb::new(&a.reg).node("SecretUser-1", "SecretUser").data();
    data["nodes"][0]["data"]["node"]["template"]["api_key"]["load_from_db"] = json!(false);
    let fid = a.flow("defaults", data, json!({})).await;
    let body = json!({"output_component": "SecretUser-1", "input_type": "any", "output_type": "any"});
    let r = a.post(&format!("/api/v1/run/{fid}"), body.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["outputs"][0]["outputs"][0]["results"]["out"]["text"], "len=10");
    let stored = a.get(&format!("/api/v1/flows/{fid}")).await.json();
    let field = &stored["data"]["nodes"][0]["data"]["node"]["template"]["api_key"];
    assert_eq!((field["load_from_db"].clone(), field["value"].clone()), (json!(false), json!("")), "stored flow unchanged");
    // v2 too; an explicit value is never replaced
    let v2 = sse(&a.post("/api/v2/workflows", json!({"flow_id": fid, "mode": "stream"})).await.text());
    let ev = v2.iter().find(|(_, e)| e["event"] == "end_vertex").unwrap();
    assert_eq!(ev.1["data"]["build_data"]["data"]["results"]["out"]["text"], "len=10", "{}", ev.1);
    let mut explicit = Fb::new(&a.reg).node("SecretUser-1", "SecretUser").val("SecretUser-1", "api_key", json!("abc")).data();
    explicit["nodes"][0]["data"]["node"]["template"]["api_key"]["load_from_db"] = json!(false);
    let eid = a.flow("explicit", explicit, json!({})).await;
    assert_eq!(a.post(&format!("/api/v1/run/{eid}"), body).await.json()["outputs"][0]["outputs"][0]["results"]["out"]["text"], "len=3");
}

#[tokio::test]
async fn flow_versions_snapshot_list_activate_and_prune() {
    let a = app_with(|c| c.max_flow_versions = 3).await;
    let g = |n: i64| json!({"nodes": [], "edges": [], "viewport": {"x": n, "y": 0, "zoom": 1}});
    let fid = a.flow("versioned", g(0), json!({})).await;
    let v1 = a.post(&format!("/api/v1/flows/{fid}/versions/"), json!({"description": "first"})).await;
    assert_eq!(v1.status, StatusCode::CREATED, "{}", v1.text());
    let v1 = v1.json();
    assert_eq!((v1["version_number"].clone(), v1["description"].clone(), v1["username"].clone()), (json!(1), json!("first"), json!("admin")));
    assert!(v1.get("data").is_none());
    a.call(Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"data": g(1)}))).await;
    let v2 = a.post(&format!("/api/v1/flows/{fid}/versions"), json!({"data": g(2), "description": "given"})).await.json();
    let list = a.get(&format!("/api/v1/flows/{fid}/versions/")).await.json();
    assert_eq!(list["max_entries"], 3);
    let nums: Vec<i64> = list["entries"].as_array().unwrap().iter().map(|e| e["version_number"].as_i64().unwrap()).collect();
    assert_eq!(nums, vec![2, 1], "newest first");
    let v1_id = v1["id"].as_str().unwrap().to_owned();
    let v2_id = v2["id"].as_str().unwrap().to_owned();
    assert_eq!(a.get(&format!("/api/v1/flows/{fid}/versions/{v1_id}")).await.json()["data"], g(0));
    // activate v1 without saving the draft (If-Match honoured), then v2 with it (the draft becomes version 3)
    let cur = a.get(&format!("/api/v1/flows/{fid}")).await.json();
    let stale = a.call_with(Method::POST, &format!("/api/v1/flows/{fid}/versions/{v1_id}/activate?save_draft=false"), None, &[("if-match", "nope")]).await;
    assert_eq!(stale.status, StatusCode::PRECONDITION_FAILED);
    let tok = cur["version_token"].as_str().unwrap();
    let act = a.call_with(Method::POST, &format!("/api/v1/flows/{fid}/versions/{v1_id}/activate?save_draft=false"), None, &[("if-match", tok)]).await;
    assert_eq!(act.status, StatusCode::OK, "{}", act.text());
    assert_eq!(act.json()["data"], g(0));
    assert_eq!(a.get(&format!("/api/v1/flows/{fid}/versions/")).await.json()["entries"].as_array().unwrap().len(), 2);
    a.post(&format!("/api/v1/flows/{fid}/versions/{v2_id}/activate"), json!({})).await;
    assert_eq!(a.get(&format!("/api/v1/flows/{fid}")).await.json()["data"], g(2));
    let entries = a.get(&format!("/api/v1/flows/{fid}/versions/")).await.json()["entries"].clone();
    assert_eq!(entries[0]["version_number"], 3);
    assert!(entries[0]["description"].as_str().unwrap().contains("Draft"));
    // prune at max_entries: the oldest go first
    a.post(&format!("/api/v1/flows/{fid}/versions/"), json!({})).await;
    let nums: Vec<i64> = a.get(&format!("/api/v1/flows/{fid}/versions/")).await.json()["entries"].as_array().unwrap().iter().map(|e| e["version_number"].as_i64().unwrap()).collect();
    assert_eq!(nums, vec![4, 3, 2]);
    // a version without data cannot be activated; delete
    let empty_flow = a.flow("empty", Value::Null, json!({})).await;
    let ev = a.post(&format!("/api/v1/flows/{empty_flow}/versions/"), json!({})).await.json();
    let r = a.post(&format!("/api/v1/flows/{empty_flow}/versions/{}/activate", ev["id"].as_str().unwrap()), json!({})).await;
    assert_eq!((r.status, r.json()["detail"].clone()), (StatusCode::BAD_REQUEST, json!("Cannot activate a version with no data")));
    assert_eq!(a.call(Method::DELETE, &format!("/api/v1/flows/{fid}/versions/{v2_id}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(a.get(&format!("/api/v1/flows/{fid}/versions/{v2_id}")).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn conflicts_version_state_fork_and_overwrite() {
    let a = app().await;
    let fid = a.flow("shared", json!({"nodes": [], "edges": []}), json!({})).await;
    let vs = a.get(&format!("/api/v1/flows/{fid}/version-state")).await.json();
    let tok = vs["version_token"].as_str().unwrap().to_owned();
    assert_eq!(vs["last_modified_by_username"], "admin");
    assert!(vs["updated_at"].is_string());
    let fork = a.post(&format!("/api/v1/flows/{fid}/fork"), json!({"data": {"nodes": [], "edges": [], "mine": true}})).await;
    assert_eq!(fork.status, StatusCode::CREATED);
    assert_eq!((fork.json()["name"].clone(), fork.json()["data"]["mine"].clone()), (json!("shared (fork)"), json!(true)));
    assert_eq!(a.post(&format!("/api/v1/flows/{fid}/fork"), json!({"name": "copy"})).await.json()["name"], "copy");
    let body = json!({"data": {"nodes": [], "edges": [], "v": 2}});
    assert_eq!(a.post(&format!("/api/v1/flows/{fid}/overwrite"), body.clone()).await.status, StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(a.call_with(Method::POST, &format!("/api/v1/flows/{fid}/overwrite"), Some(body.clone()), &[("if-match", "old")]).await.status, StatusCode::CONFLICT);
    let ok = a.call_with(Method::POST, &format!("/api/v1/flows/{fid}/overwrite"), Some(body), &[("if-match", &tok)]).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(ok.json()["data"]["v"], 2);
    let versions = a.get(&format!("/api/v1/flows/{fid}/versions/")).await.json();
    let archived = a.get(&format!("/api/v1/flows/{fid}/versions/{}", versions["entries"][0]["id"].as_str().unwrap())).await.json();
    assert_eq!(archived["data"], json!({"nodes": [], "edges": []}), "the replaced graph is archived");
}

async fn flows_named(a: &App, names: &[&str]) -> Vec<String> {
    let mut out = vec![];
    for n in names {
        out.push(a.flow(n, json!({"nodes": [], "edges": []}), json!({})).await);
    }
    out
}

fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut zw = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (n, b) in files {
        zw.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
        zw.write_all(b).unwrap();
    }
    zw.finish().unwrap().into_inner()
}

#[tokio::test]
async fn zip_download_and_upload_round_trip_for_flows_and_projects() {
    let a = app().await;
    let ids = flows_named(&a, &["Alpha", "Beta", "Alpha/x"]).await;
    let dl = a.post("/api/v1/flows/download/", json!(ids)).await;
    assert_eq!(dl.headers["content-type"], "application/x-zip-compressed");
    let cd = dl.headers["content-disposition"].to_str().unwrap().to_owned();
    assert!(cd.contains("_langflow_flows.zip"), "{cd}");
    assert!(dl.body.starts_with(b"PK\x03\x04"));
    assert_eq!(a.post("/api/v1/flows/download/", json!(["00000000-0000-4000-8000-000000000000"])).await.json()["detail"], "No flows found.");
    let up = a.multipart("/api/v1/flows/upload/", "flows.zip", &dl.body).await;
    assert_eq!(up.status, StatusCode::CREATED, "{}", up.text());
    let mut names: Vec<String> = up.json().as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap().to_owned()).collect();
    names.sort();
    assert_eq!(names, vec!["Alpha (1)", "Alpha/x (1)", "Beta (1)"]);
    // project: download as ZIP, upload creates a project named after the file
    let pid = a.post("/api/v1/projects/", json!({"name": "My work", "flows_list": ids})).await.json()["id"].as_str().unwrap().to_owned();
    let pz = a.get(&format!("/api/v1/projects/download/{pid}")).await;
    let fname = pz.headers["content-disposition"].to_str().unwrap().split("filename=\"").nth(1).unwrap().trim_end_matches('"').to_owned();
    assert!(fname.ends_with("_My_work_flows.zip"), "{fname}");
    let r = a.multipart("/api/v1/projects/upload/", &fname, &pz.body).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    assert_eq!(r.json().as_array().unwrap().len(), 3);
    let projects = a.get("/api/v1/projects/").await.json();
    assert!(projects.as_array().unwrap().iter().any(|p| p["name"] == "My work (1)"), "{projects}");
    // guards surface as 422
    assert_eq!(a.multipart("/api/v1/flows/upload/", "bad.zip", &zip_of(&[("../x.json", b"{}")])).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.multipart("/api/v1/flows/upload/", "bad.zip", &zip_of(&[("run.sh", b"echo")])).await.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn variable_detections_from_versions_and_flows() {
    let a = app().await;
    a.post("/api/v1/variables/", json!({"name": "OPENAI_API_KEY", "value": "x", "type": "Credential"})).await;
    a.post("/api/v1/variables/", json!({"name": "UNUSED", "value": "x"})).await;
    let data = Fb::new(&a.reg)
        .node("SecretUser-1", "SecretUser")
        .val("SecretUser-1", "api_key", json!("OPENAI_API_KEY"))
        .load_from_db("SecretUser-1", "api_key")
        .node("SecretUser-2", "SecretUser")
        .val("SecretUser-2", "api_key", json!("NOT_A_VARIABLE"))
        .load_from_db("SecretUser-2", "api_key")
        .data();
    let fid = a.flow("detect", data, json!({})).await;
    let vid = a.post(&format!("/api/v1/flows/{fid}/versions/"), json!({})).await.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(a.post("/api/v1/variables/detections", json!({"flow_version_ids": [vid]})).await.json(), json!({"variables": ["OPENAI_API_KEY"]}));
    assert_eq!(a.post("/api/v1/variables/detections", json!({"flow_ids": [fid]})).await.json()["variables"], json!(["OPENAI_API_KEY"]));
    let missing = a.post("/api/v1/variables/detections", json!({"flow_version_ids": ["nope"]})).await;
    assert_eq!((missing.status, missing.json()["detail"].clone()), (StatusCode::NOT_FOUND, json!("Flow version nope not found")));
}

#[tokio::test]
async fn starters_are_served_from_the_fixture_directory() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/starters");
    let a = app_with(move |c| c.starters_dir = Some(dir)).await;
    let all = a.get("/api/v1/starter-projects/").await.json();
    assert_eq!(all.as_array().unwrap().len(), 27);
    assert!(all.as_array().unwrap().iter().all(|s| s["data"]["nodes"].is_array()));
    let rows = a.get("/api/v1/flows/basic_examples/").await.json();
    assert_eq!(rows.as_array().unwrap().len(), 27);
    let bp = rows.as_array().unwrap().iter().find(|r| r["name"] == "Basic Prompting").unwrap();
    assert_eq!((bp["locked"].clone(), bp["folder_name"].clone()), (json!(true), json!("Starter Projects")));
    assert_eq!(a.get("/api/v1/flows/basic_examples/").await.json()[0]["id"], rows[0]["id"], "ids are stable");
    // every starter imports through the normal upload path
    for s in all.as_array().unwrap() {
        let r = a.multipart("/api/v1/flows/upload/", "starter.json", &serde_json::to_vec(s).unwrap()).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}: {}", s["name"], r.text());
    }
    assert_eq!(app().await.get("/api/v1/starter-projects/").await.json(), json!([]), "no directory, no starters");
}

#[tokio::test]
async fn monitor_session_bulk_delete_and_job_queue() {
    let a = app().await;
    let id = a.flow("hist", pipeline(&a.reg, "Upper"), json!({})).await;
    for s in ["s1", "s2", "s3"] {
        a.post(&format!("/api/v1/run/{id}"), json!({"input_value": "x", "session_id": s})).await;
    }
    let r = a.call(Method::DELETE, "/api/v1/monitor/messages/sessions", Some(json!(["s1", "s2"]))).await;
    assert_eq!(r.json()["deleted"], 4);
    assert_eq!(a.get("/api/v1/monitor/messages/sessions").await.json(), json!(["s3"]));
    let q = a.get("/api/v1/monitor/job_queue").await.json();
    assert_eq!((q["queue_size"].clone(), q["active_jobs"].clone()), (json!(0), json!([])));
}

#[tokio::test]
async fn public_builds_run_public_flows_for_anonymous_clients_only() {
    let a = secure().await;
    let admin = admin_bearer(&a).await;
    let fid = a.call_with(Method::POST, "/api/v1/flows/", Some(json!({"name": "pub", "data": pipeline(&a.reg, "Upper")})), &[("authorization", &admin)]).await.json()["id"].as_str().unwrap().to_owned();
    // a private flow is refused (the route itself is public)
    assert_eq!(a.post(&format!("/api/v1/build_public_tmp/{fid}/flow"), json!({})).await.status, StatusCode::FORBIDDEN);
    a.call_with(Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"access_type": "PUBLIC"})), &[("authorization", &admin)]).await;
    let r = a.post(&format!("/api/v1/build_public_tmp/{fid}/flow"), json!({"inputs": {"input_value": "anon", "session": "chat"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let cookie = r.headers["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
    assert!(cookie.starts_with("client_id="));
    let job = r.json()["job_id"].as_str().unwrap().to_owned();
    assert_eq!(a.get(&format!("/api/v1/build_public_tmp/{job}/events")).await.status, StatusCode::NOT_FOUND, "other clients cannot read it");
    let ev = a.call_with(Method::GET, &format!("/api/v1/build_public_tmp/{job}/events"), None, &[("cookie", &cookie)]).await;
    let names: Vec<String> = ndjson(&ev.text()).iter().map(|e| e["event"].as_str().unwrap().to_owned()).collect();
    assert_eq!(names.last().map(String::as_str), Some("end"));
    // the run's messages belong to the owner, in a session namespaced by the client id
    let client = cookie.trim_start_matches("client_id=");
    let msgs = a.call_with(Method::GET, &format!("/api/v1/monitor/messages?session_id={client}_chat"), None, &[("authorization", &admin)]).await.json();
    assert_eq!(msgs.as_array().unwrap().len(), 2, "{msgs}");
    // rate limit: 10 starts per minute per client
    let mut last = StatusCode::OK;
    for _ in 0..10 {
        last = a.call_with(Method::POST, &format!("/api/v1/build_public_tmp/{fid}/flow"), Some(json!({})), &[("cookie", &cookie)]).await.status;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

async fn secure() -> App {
    app_with(|c| {
        c.auth.auto_login = Some(false);
        c.auth.superuser = "admin".into();
        c.auth.superuser_password = Some("admin-password".into());
    })
    .await
}

async fn admin_bearer(a: &App) -> String {
    let req = axum::http::Request::builder()
        .method(Method::POST)
        .uri("/api/v1/login")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(axum::body::Body::from("username=admin&password=admin-password"))
        .unwrap();
    format!("Bearer {}", a.send(req).await.json()["access_token"].as_str().unwrap())
}

#[tokio::test]
async fn webhook_events_stream_webhook_runs_to_subscribers() {
    use futures::StreamExt;
    use tower::ServiceExt;
    let a = app().await;
    let data = Fb::new(&a.reg).node("Webhook-1", "Webhook").node("ChatOutput-1", "ChatOutput").edge("Webhook-1", "out", "ChatOutput-1", "input_value").data();
    let id = a.flow("hooked", data, json!({"webhook": true, "endpoint_name": "hooked"})).await;
    let req = axum::http::Request::builder().uri("/api/v1/webhook-events/hooked").body(axum::body::Body::empty()).unwrap();
    let resp = a.router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    assert_eq!(resp.headers()["x-accel-buffering"], "no");
    let mut body = resp.into_body().into_data_stream();
    let mut text = String::new();
    // the subscription exists once the response started: trigger the webhook now
    let first = body.next().await.unwrap().unwrap();
    text.push_str(&String::from_utf8_lossy(&first));
    assert!(text.starts_with("event: connected\ndata: {"), "{text}");
    assert!(text.contains(&id));
    let hook = axum::http::Request::builder().method(Method::POST).uri("/api/v1/webhook/hooked").body(axum::body::Body::from("{\"n\":1}")).unwrap();
    assert_eq!(a.send(hook).await.status, StatusCode::ACCEPTED);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !text.contains("event: end\n") {
            let chunk = body.next().await.unwrap().unwrap();
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .expect("the webhook run is streamed");
    for e in ["event: vertices_sorted\n", "event: end_vertex\n", "event: add_message\n"] {
        assert!(text.contains(e), "{e} missing in {text}");
    }
    // unknown or foreign flows are 404
    assert_eq!(a.get("/api/v1/webhook-events/nope").await.status, StatusCode::NOT_FOUND);
}

/// Read SSE frames from a streaming body until `pred` holds for the accumulated text.
async fn read_until(body: &mut axum::body::BodyDataStream, text: &mut String, pred: impl Fn(&str) -> bool) {
    use futures::StreamExt;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !pred(text) {
            let chunk = body.next().await.expect("stream open").unwrap();
            text.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await
    .expect("expected frames arrive");
}

#[tokio::test]
async fn mcp_sse_sessions_project_servers_and_persisted_tool_runs() {
    use tower::ServiceExt;
    let a = app().await;
    let pid = a.post("/api/v1/projects/", json!({"name": "Tools"})).await.json()["id"].as_str().unwrap().to_owned();
    let in_project = a.flow("Shout", pipeline(&a.reg, "Upper"), json!({"mcp_enabled": true, "folder_id": pid})).await;
    a.flow("Elsewhere", pipeline(&a.reg, "Echo"), json!({"mcp_enabled": true})).await;
    // HEAD probes
    for uri in ["/api/v1/mcp/sse", "/api/v1/mcp/"] {
        let r = a.call(Method::HEAD, uri, None).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
    }
    // global SSE: endpoint event, POST message, response on the stream
    let resp = a.router.clone().oneshot(axum::http::Request::builder().uri("/api/v1/mcp/sse").body(axum::body::Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    let mut body = resp.into_body().into_data_stream();
    let mut text = String::new();
    read_until(&mut body, &mut text, |t| t.contains("\n\n")).await;
    assert!(text.starts_with("event: endpoint\ndata: /api/v1/mcp/?session_id="), "{text}");
    let endpoint = text.lines().nth(1).unwrap().trim_start_matches("data: ").to_owned();
    let r = a.post(&endpoint, json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED);
    read_until(&mut body, &mut text, |t| t.contains("event: message")).await;
    let msg: Value = serde_json::from_str(text.split("event: message\ndata: ").nth(1).unwrap().lines().next().unwrap()).unwrap();
    assert_eq!(msg["id"], 7);
    assert_eq!(msg["result"]["tools"].as_array().unwrap().len(), 2, "the global server sees every MCP flow of the caller");
    assert_eq!(a.post("/api/v1/mcp/?session_id=unknown", json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})).await.status, StatusCode::NOT_FOUND);
    // project server: only the project's flows, on streamable HTTP and SSE
    let list = a.post(&format!("/api/v1/mcp/project/{pid}/streamable"), json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await.json();
    let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["shout"]);
    let resp = a.router.clone().oneshot(axum::http::Request::builder().uri(format!("/api/v1/mcp/project/{pid}/sse")).body(axum::body::Body::empty()).unwrap()).await.unwrap();
    let mut pbody = resp.into_body().into_data_stream();
    let mut ptext = String::new();
    read_until(&mut pbody, &mut ptext, |t| t.contains("\n\n")).await;
    assert!(ptext.contains(&format!("data: /api/v1/mcp/project/{pid}/?session_id=")), "{ptext}");
    let pend = ptext.lines().nth(1).unwrap().trim_start_matches("data: ").to_owned();
    assert_eq!(a.post(&endpoint.replace("/api/v1/mcp/", &format!("/api/v1/mcp/project/{pid}/")), json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})).await.status, StatusCode::NOT_FOUND, "a global session is not a project session");
    // a tool call through the project server runs the flow and stores its messages
    a.post(&pend, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "shout", "arguments": {"input_value": "mcp run", "session_id": "mcp-session"}}})).await;
    read_until(&mut pbody, &mut ptext, |t| t.contains("event: message")).await;
    assert!(ptext.contains("MCP RUN"), "{ptext}");
    let msgs = a.get("/api/v1/monitor/messages?session_id=mcp-session").await.json();
    assert_eq!(msgs.as_array().unwrap().len(), 2, "MCP tool runs are persisted: {msgs}");
    assert!(!a.get(&format!("/api/v1/monitor/builds?flow_id={in_project}")).await.json()["vertex_builds"].as_object().unwrap().is_empty());
    // project settings: list, bulk patch, auth settings
    let tools = a.get(&format!("/api/v1/mcp/project/{pid}")).await.json();
    assert_eq!(tools["tools"][0]["id"].as_str(), Some(in_project.as_str()));
    assert_eq!(tools["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(tools["server_name"], "lf-tools");
    let patched = a.call(Method::PATCH, &format!("/api/v1/mcp/project/{pid}"), Some(json!({"settings": [{"id": in_project, "mcp_enabled": true, "action_name": "yell", "action_description": "Yells"}], "auth_settings": {"auth_type": "apikey"}}))).await;
    assert_eq!(patched.json()["updated"], 1);
    let tools = a.get(&format!("/api/v1/mcp/project/{pid}")).await.json();
    assert_eq!((tools["tools"][0]["action_name"].clone(), tools["auth_settings"]["auth_type"].clone()), (json!("yell"), json!("apikey")));
    assert_eq!(a.call(Method::PATCH, &format!("/api/v1/mcp/project/{pid}"), Some(json!({"auth_settings": {"auth_type": "oauth"}}))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.get("/api/v1/mcp/project/00000000-0000-4000-8000-000000000000").await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn models_api_providers_configuration_enabled_models_and_defaults() {
    let a = app().await;
    let providers = a.get("/api/v1/models/providers").await.json();
    assert!(providers.as_array().unwrap().iter().any(|p| p == "OpenAI") && providers.as_array().unwrap().iter().any(|p| p == "Anthropic"));
    let d = a.get("/api/v1/models/provider-descriptors").await.json();
    assert!(d.as_array().unwrap().iter().any(|x| x["provider_id"] == "google-generative-ai" && x["display_name"] == "Google Generative AI"));
    let mapping = a.get("/api/v1/models/provider-variable-mapping").await.json();
    assert_eq!(mapping["OpenAI"][0]["variable_key"], "OPENAI_API_KEY");
    assert_eq!(mapping["IBM WatsonX"].as_array().unwrap().len(), 3);
    // nothing configured yet
    let st = a.get("/api/v1/models/enabled_providers").await.json();
    assert_eq!((st["enabled_providers"].clone(), st["provider_status"]["OpenAI"].clone()), (json!([]), json!(false)));
    assert_eq!(a.get("/api/v1/model_options/language").await.json(), json!([]));
    // configuring a provider = storing its required variables
    a.post("/api/v1/variables/", json!({"name": "OPENAI_API_KEY", "value": "sk-test", "type": "Credential"})).await;
    let st = a.get("/api/v1/models/enabled_providers?providers=OpenAI,Anthropic").await.json();
    assert_eq!(st["enabled_providers"], json!(["OpenAI"]));
    assert_eq!(st["provider_status"].as_object().unwrap().len(), 2);
    let models = a.get("/api/v1/models?model_type=language").await.json();
    let first = &models[0];
    assert_eq!((first["provider"].clone(), first["is_configured"].clone()), (json!("OpenAI"), json!(true)), "configured providers first");
    assert!(first["num_models"].as_u64().unwrap() > 5);
    let gpt = first["models"].as_array().unwrap().iter().find(|m| m["metadata"]["tool_calling"] == true).expect("a tool-calling OpenAI model");
    let gpt_name = gpt["model_name"].as_str().unwrap().to_owned();
    assert!(!gpt_name.contains('/'));
    assert_eq!(gpt["metadata"]["enabled"], true);
    let emb = a.get("/api/v1/models?provider=OpenAI&model_type=embedding").await.json();
    assert_eq!(emb.as_array().unwrap().len(), 1);
    assert!(emb[0]["models"].as_array().unwrap().iter().all(|m| m["metadata"]["model_type"] == "embeddings"));
    // disable one model: it leaves the dropdown options
    let opts = a.get("/api/v1/model_options/language").await.json();
    assert!(opts.as_array().unwrap().iter().any(|o| o["name"] == json!(gpt_name)));
    let r = a.post("/api/v1/models/enabled_models", json!([{"provider": "OpenAI", "model_id": gpt_name, "enabled": false}])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(a.get("/api/v1/models/enabled_models").await.json()["enabled_models"]["OpenAI"][&gpt_name], false);
    assert!(!a.get("/api/v1/model_options/language").await.json().as_array().unwrap().iter().any(|o| o["name"] == json!(gpt_name)));
    assert_eq!(a.post("/api/v1/models/enabled_models", json!([{"provider": "Nope", "model_id": "x", "enabled": true}])).await.status, StatusCode::BAD_REQUEST);
    // default model round trip
    assert_eq!(a.get("/api/v1/models/default_model?model_type=language").await.json(), json!({"default_model": null}));
    let set = a.post("/api/v1/models/default_model", json!({"model_name": gpt_name, "provider": "OpenAI", "model_type": "language"})).await.json();
    assert_eq!(set["default_model"]["provider"], "OpenAI");
    assert_eq!(a.get("/api/v1/models/default_model").await.json()["default_model"]["model_name"], json!(gpt_name));
    assert_eq!(a.call(Method::DELETE, "/api/v1/models/default_model?model_type=language", None).await.json(), json!({"default_model": null}));
    assert_eq!(a.get("/api/v1/models/default_model?model_type=language").await.json(), json!({"default_model": null}));
    assert_eq!(a.get("/api/v1/models/default_model?model_type=video").await.status, StatusCode::BAD_REQUEST);
    // the internal variables are ordinary (Generic) variables of the user
    let names: Vec<String> = a.get("/api/v1/variables/").await.json().as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap().to_owned()).collect();
    assert!(names.contains(&"__disabled_models__".to_owned()));
}

#[tokio::test]
async fn v1_streams_keep_the_old_output_meta_shape() {
    let a = app().await;
    let id = a.flow("meta", pipeline(&a.reg, "Upper"), json!({})).await;
    let job = a.post(&format!("/api/v1/build/{id}/flow"), json!({"inputs": {"input_value": "x"}})).await.json()["job_id"].as_str().unwrap().to_owned();
    let ev = ndjson(&a.get(&format!("/api/v1/build/{job}/events")).await.text());
    let ends: Vec<&Value> = ev.iter().filter(|e| e["event"] == "end_vertex").collect();
    assert!(!ends.is_empty());
    for e in &ends {
        let meta = &e["data"]["output_meta"];
        assert!(meta.get("is_terminal").is_none() && meta.get("component_id").is_none(), "{meta}");
    }
    assert!(ends.iter().any(|e| e["data"]["output_meta"]["out"]["types"].is_array() || e["data"]["output_meta"]["message"]["types"].is_array()));
    // the v2 stream carries the full metadata
    let v2 = sse(&a.post("/api/v2/workflows", json!({"flow_id": id, "input_value": "x", "mode": "stream"})).await.text());
    let end = v2.iter().find(|(_, e)| e["event"] == "end_vertex").unwrap();
    assert!(end.1["data"]["output_meta"]["is_terminal"].is_boolean());
}

#[tokio::test]
async fn project_mcp_apikey_auth_refuses_credential_less_auto_login_callers() {
    let a = app().await;
    let pid = a.post("/api/v1/projects/", json!({"name": "Locked"})).await.json()["id"].as_str().unwrap().to_owned();
    let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    assert_eq!(a.post(&format!("/api/v1/mcp/project/{pid}/streamable"), ping.clone()).await.status, StatusCode::OK);
    a.call(Method::PATCH, &format!("/api/v1/mcp/project/{pid}"), Some(json!({"auth_settings": {"auth_type": "apikey"}}))).await;
    assert_eq!(a.post(&format!("/api/v1/mcp/project/{pid}/streamable"), ping.clone()).await.status, StatusCode::FORBIDDEN);
    let key = a.post("/api/v1/api_key/", json!({"name": "mcp"})).await.json()["api_key"].as_str().unwrap().to_owned();
    assert_eq!(a.call_with(Method::POST, &format!("/api/v1/mcp/project/{pid}/streamable"), Some(ping), &[("x-api-key", &key)]).await.status, StatusCode::OK);
}

#[tokio::test]
async fn public_flow_is_readable_anonymously_without_owner_fields_or_secrets() {
    let a = secure().await;
    let admin = admin_bearer(&a).await;
    let data = Fb::new(&a.reg).node("ChatInput-1", "ChatInput").node("Key-1", "SecretUser").val("Key-1", "api_key", json!("sk-owner-secret")).data();
    let created = a.call_with(Method::POST, "/api/v1/flows/", Some(json!({"name": "shared", "description": "for everyone", "data": data})), &[("authorization", &admin)]).await.json();
    let fid = created["id"].as_str().unwrap().to_owned();
    let url = format!("/api/v1/flows/public_flow/{fid}");
    // private flows and unknown ids look the same to an anonymous caller
    let private = a.get(&url).await;
    assert_eq!(private.status, StatusCode::NOT_FOUND);
    assert_eq!(private.json()["detail"], "Flow not found");
    assert_eq!(a.get("/api/v1/flows/public_flow/00000000-0000-0000-0000-000000000000").await.status, StatusCode::NOT_FOUND);
    // the owner gets no shortcut either: the route only answers for PUBLIC flows
    assert_eq!(a.call_with(Method::GET, &url, None, &[("authorization", &admin)]).await.status, StatusCode::NOT_FOUND);
    a.call_with(Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"access_type": "PUBLIC"})), &[("authorization", &admin)]).await;
    let r = a.get(&url).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let f = r.json();
    assert_eq!((f["id"].as_str(), f["name"].as_str(), f["description"].as_str(), f["access_type"].as_str()), (Some(fid.as_str()), Some("shared"), Some("for everyone"), Some("PUBLIC")));
    assert_eq!(f["public_access"], json!({"can_read": true, "can_execute": true}));
    for owner_field in ["user_id", "folder_id", "version_token"] {
        assert!(f.get(owner_field).is_none(), "{owner_field} leaked: {f}");
    }
    assert!(!r.text().contains("sk-owner-secret"), "secret value leaked");
    let key = f["data"]["nodes"].as_array().unwrap().iter().find(|n| n["id"] == "Key-1").unwrap();
    assert_eq!(key["data"]["node"]["template"]["api_key"]["value"], "");
    // the stored flow keeps its secret
    assert!(a.call_with(Method::GET, &format!("/api/v1/flows/{fid}"), None, &[("authorization", &admin)]).await.text().contains("sk-owner-secret"));
    assert_eq!(a.get(&format!("{url}/")).await.status, StatusCode::OK, "trailing slash");
    // back to private: gone again
    a.call_with(Method::PATCH, &format!("/api/v1/flows/{fid}"), Some(json!({"access_type": "PRIVATE"})), &[("authorization", &admin)]).await;
    assert_eq!(a.get(&url).await.status, StatusCode::NOT_FOUND);
}

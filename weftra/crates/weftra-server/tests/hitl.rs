//! Human-in-the-loop through the HTTP API: pause -> suspended job + card -> pending -> resume
//! (allowed / denied / late decisions) -> completion, restart survival, build path, stop.

mod common;

use axum::http::StatusCode;
use common::*;
use weftra_server::{AppState, DatabaseLocation, ServerConfig};
use serde_json::{json, Value};

async fn file_app(dir: &tempfile::TempDir) -> App {
    let mut cfg = ServerConfig::in_memory(dir.path().join("files"));
    cfg.database = DatabaseLocation::File(dir.path().join("db.sqlite"));
    cfg.secret_key = weftra_server::SecretKeySource::Passphrase("a-fixed-test-passphrase-of-some-length".into());
    let state = AppState::new(cfg, registry()).await.unwrap();
    App::from_state(state, tempfile::tempdir().unwrap())
}

async fn wait_status(a: &App, job: &str, want: &str) -> Value {
    let mut last = Value::Null;
    for _ in 0..200 {
        last = a.get(&format!("/api/v2/workflows?job_id={job}")).await.json();
        if last["status"] == json!(want) {
            return last;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("job {job} never reached {want}: {last}");
}

/// Start a background run of the gated flow and wait until it is suspended.
async fn suspended_job(a: &App, fid: &str, input: &str) -> (String, Value) {
    let r = a.post("/api/v2/workflows", json!({"flow_id": fid, "input_value": input, "mode": "background"})).await;
    assert_eq!(r.status, StatusCode::ACCEPTED, "{}", r.text());
    let job = r.json()["job_id"].as_str().unwrap().to_owned();
    let s = wait_status(a, &job, "suspended").await;
    (job, s)
}

#[tokio::test]
async fn stream_pause_suspends_then_resume_completes_on_the_chosen_branch() {
    let a = app().await;
    let fid = a.flow("gated", gated(&a.reg, false), json!({})).await;
    let r = a.post("/api/v2/workflows", json!({"flow_id": fid, "input_value": "deploy", "mode": "stream"})).await;
    assert_eq!(r.status, StatusCode::OK);
    let job = r.headers["x-job-id"].to_str().unwrap().to_owned();
    let frames = sse_data(&r.text());
    let names: Vec<&str> = frames.iter().map(|f| f["event"].as_str().unwrap()).collect();
    assert_eq!(names.last(), Some(&"human_input_required"), "{names:?}");
    assert!(!names.contains(&"end"), "a paused stream has no end: {names:?}");
    let req = frames.last().unwrap()["data"].clone();
    assert_eq!(req["request_id"], json!(format!("Gate-1:{job}")), "request ids embed the job id");
    assert_eq!(req["allowed_decisions"], json!(["approve", "reject"]));

    // status, pending list and the persisted card
    let s = wait_status(&a, &job, "suspended").await;
    assert_eq!(s["pending_request"]["request_id"], req["request_id"]);
    let pending = a.get(&format!("/api/v2/workflows/pending?flow_id={fid}")).await.json();
    assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
    assert_eq!((pending[0]["job_id"].clone(), pending[0]["prompt"].clone(), pending[0]["session_id"].clone()), (json!(job), json!("approve deploy?"), json!(fid)));
    let msgs = a.get(&format!("/api/v1/monitor/messages?flow_id={fid}")).await.json();
    let card = msgs.as_array().unwrap().iter().find(|m| m["category"] == "human_input").expect("card message").clone();
    assert_eq!(card["content_blocks"][0]["contents"][0]["job_id"], json!(job));

    // wrong request id -> 409, decision outside allowed_decisions -> 422
    let uri = format!("/api/v2/workflows/{job}/resume");
    let r = a.post(&uri, json!({"request_id": "Gate-1:other", "decision": {"action_id": "approve"}})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let r = a.post(&uri, json!({"request_id": req["request_id"], "decision": {"action_id": "maybe"}})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["detail"]["code"], "INVALID_DECISION");
    let r = a.post(&uri, json!({"request_id": req["request_id"], "decision": null})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "a missing decision is not allowed either");
    assert_eq!(a.post("/api/v2/workflows/nope/resume", json!({"request_id": "x"})).await.status, StatusCode::NOT_FOUND);

    let r = a.post(&uri, json!({"request_id": req["request_id"], "decision": {"action_id": "approve"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["status"], "resuming");
    let done = wait_status(&a, &job, "completed").await;
    assert_eq!(done["output"]["text"], json!("approve: deploy"), "{done}");
    assert!(done["outputs"].get("ChatOutput-R").is_none(), "the rejected branch did not run: {done}");

    // single use
    let r = a.post(&uri, json!({"request_id": req["request_id"], "decision": {"action_id": "approve"}})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    // the card records the answer; nothing is pending any more
    let msgs = a.get(&format!("/api/v1/monitor/messages?flow_id={fid}")).await.json();
    let card = msgs.as_array().unwrap().iter().find(|m| m["category"] == "human_input").unwrap().clone();
    assert_eq!(card["content_blocks"][0]["contents"][0]["submitted_action"], "approve");
    assert_eq!(a.get(&format!("/api/v2/workflows/pending?flow_id={fid}")).await.json(), json!([]));

    // the event log continues the numbering across the resume and ends with `end`
    let ev = a.get(&format!("/api/v2/workflows/{job}/events")).await.text();
    let ids = sse_ids(&ev);
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "ids strictly increase: {ids:?}");
    let names: Vec<String> = sse_data(&ev).iter().map(|f| f["event"].as_str().unwrap().to_owned()).collect();
    let pause_at = names.iter().position(|n| n == "human_input_required").unwrap();
    assert_eq!(names.last().map(String::as_str), Some("end"));
    assert!(pause_at < names.len() - 1);
    // replay after the pause only
    let tail = a.call_with(axum::http::Method::GET, &format!("/api/v2/workflows/{job}/events"), None, &[("last-event-id", &ids[pause_at].to_string())]).await.text();
    assert_eq!(sse_ids(&tail).first(), Some(&(ids[pause_at] + 1)));
}

#[tokio::test]
async fn suspended_jobs_survive_a_restart_and_late_answers_take_the_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let (job, rid, fid) = {
        let a = file_app(&dir).await;
        let fid = a.flow("late", gated(&a.reg, true), json!({})).await;
        let (job, s) = suspended_job(&a, &fid, "ship").await;
        (job, s["pending_request"]["request_id"].as_str().unwrap().to_owned(), fid)
    };
    let b = file_app(&dir).await;
    let s = b.get(&format!("/api/v2/workflows?job_id={job}")).await.json();
    assert_eq!(s["status"], "suspended", "suspended jobs are not failed as worker_lost: {s}");
    assert_eq!(b.get(&format!("/api/v2/workflows/pending?flow_id={fid}")).await.json().as_array().unwrap().len(), 1);
    // `approve` is allowed but late: rerouted to the fallback `reject`
    let r = b.post(&format!("/api/v2/workflows/{job}/resume"), json!({"request_id": rid, "decision": {"action_id": "approve"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let done = wait_status(&b, &job, "completed").await;
    assert_eq!(done["output"]["text"], json!("REJECT: SHIP"), "{done}");
}

#[tokio::test]
async fn sync_mode_returns_the_suspended_job_and_request_variables_are_stored_encrypted() {
    let a = app().await;
    let fid = a.flow("sync", gated(&a.reg, false), json!({})).await;
    let r = a.post("/api/v2/workflows", json!({"flow_id": fid, "input_value": "x", "mode": "sync", "globals": {"api_token": "s3cr3t-value"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let v = r.json();
    assert_eq!(v["status"], "suspended");
    let job = v["job_id"].as_str().expect("job id of the suspended run").to_owned();
    assert_eq!(v["pending_request"]["kind"], "node_input");
    let store = a.state.store.clone();
    let row = store.get_job(&a.su().await, &job).await.unwrap().unwrap();
    let raw = row.resume_state.unwrap().to_string();
    assert!(!raw.contains("s3cr3t-value"), "request variables are encrypted at rest");
    assert!(row.checkpoint.is_some());
    let r = a.post(&format!("/api/v2/workflows/{job}/resume"), json!({"request_id": v["pending_request"]["request_id"], "decision": {"action_id": "reject"}})).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(wait_status(&a, &job, "completed").await["output"]["text"], json!("REJECT: X"));
}

#[tokio::test]
async fn build_pause_resumes_through_the_v2_route() {
    let a = app().await;
    let fid = a.flow("build", gated(&a.reg, false), json!({})).await;
    let r = a.post(&format!("/api/v1/build/{fid}/flow"), json!({"inputs": {"input_value": "b"}})).await;
    let job = r.json()["job_id"].as_str().unwrap().to_owned();
    let ev = ndjson(&a.get(&format!("/api/v1/build/{job}/events")).await.text());
    assert_eq!(names(&ev).last(), Some(&"human_input_required"), "{:?}", names(&ev));
    let rid = ev.last().unwrap()["data"]["request_id"].clone();
    wait_status(&a, &job, "suspended").await;
    let r = a.post(&format!("/api/v2/workflows/{job}/resume"), json!({"request_id": rid, "decision": {"action_id": "approve"}})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    // the build's event stream continues with the rest of the run
    let ev = ndjson(&a.get(&format!("/api/v1/build/{job}/events")).await.text());
    let n = names(&ev);
    assert_eq!(n.last(), Some(&"end"), "{n:?}");
    assert!(ev.iter().any(|e| e["event"] == "end_vertex" && e["data"]["build_data"]["id"] == "ChatOutput-A"));
    wait_status(&a, &job, "completed").await;
}

#[tokio::test]
async fn v1_run_reports_the_pause_and_stop_cancels_a_suspended_job() {
    let a = app().await;
    let fid = a.flow("v1", gated(&a.reg, false), json!({})).await;
    let r = a.post(&format!("/api/v1/run/{fid}"), json!({"input_value": "q"})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let d = r.json()["detail"].clone();
    assert_eq!(d["code"], "HUMAN_INPUT_REQUIRED");
    let job = d["job_id"].as_str().unwrap().to_owned();
    let r = a.post("/api/v2/workflows/stop", json!({"job_id": job})).await;
    assert_eq!(r.json()["message"], "Job cancelled successfully");
    assert_eq!(a.get(&format!("/api/v2/workflows?job_id={job}")).await.json()["status"], "cancelled");
    let r = a.post(&format!("/api/v2/workflows/{job}/resume"), json!({"request_id": d["pending_request"]["request_id"], "decision": {"action_id": "approve"}})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let msgs = a.get(&format!("/api/v1/monitor/messages?flow_id={fid}")).await.json();
    let card = msgs.as_array().unwrap().iter().find(|m| m["category"] == "human_input").unwrap().clone();
    assert_eq!(card["content_blocks"][0]["contents"][0]["superseded"], true);
}

#[tokio::test]
async fn suspended_jobs_expire_after_the_ttl() {
    let a = app_with(|c| c.suspended_job_ttl_secs = 0).await;
    let fid = a.flow("ttl", gated(&a.reg, false), json!({})).await;
    let (job, s) = suspended_job(&a, &fid, "t").await;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let r = a.post(&format!("/api/v2/workflows/{job}/resume"), json!({"request_id": s["pending_request"]["request_id"], "decision": {"action_id": "approve"}})).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(a.get(&format!("/api/v2/workflows?job_id={job}")).await.json()["status"], "timed_out");
}

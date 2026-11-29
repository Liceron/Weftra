//! Triggers (spec 10 2.14) over the shipped wiring: reconciliation from flow saves, the owner API, the
//! signed ingress route, the scheduler and dispatcher driven with a fake clock, retries to `dead`,
//! per-user isolation and the migration on an existing database.
#![cfg(feature = "builtin-components")]

mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Duration, Utc};
use common::*;
use weftra_core::ComponentRegistry;
use weftra_server::triggers::{dispatch_pass, ingress, scheduler_tick, TriggerStore};
use weftra_server::{DatabaseLocation, FlowStore, ServerConfig, SqliteStore};
use serde_json::{json, Value};

const ADMIN_PW: &str = "admin-password-1";

async fn builtin_app() -> App {
    builtin_app_with(false).await
}

/// `on_disk`: a file database (reader pool + the single writer connection) instead of the in-memory one.
async fn builtin_app_with(on_disk: bool) -> App {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = ServerConfig::in_memory(dir.path().join("files"));
    if on_disk {
        cfg.database = DatabaseLocation::File(dir.path().join("flow.db"));
    }
    cfg.auth.auto_login = Some(false);
    cfg.auth.superuser = "admin".into();
    cfg.auth.superuser_password = Some(ADMIN_PW.into());
    cfg.model_override = Some("fake".into());
    let state = weftra_server::host::builtin_state(cfg).await.unwrap();
    App::from_state(state, dir)
}

struct Tok(String);

async fn login(a: &App, user: &str, pw: &str) -> Tok {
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

async fn call(a: &App, t: &Tok, m: Method, uri: &str, body: Option<Value>) -> Resp {
    a.call_with(m, uri, body, &[("authorization", &t.0)]).await
}

async fn admin(a: &App) -> Tok {
    login(a, "admin", ADMIN_PW).await
}

async fn new_user(a: &App, admin: &Tok, name: &str) -> Tok {
    let r = call(a, admin, Method::POST, "/api/v1/users/", Some(json!({"username": name, "password": "pw-of-user"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    login(a, name, "pw-of-user").await
}

fn reg(a: &App) -> Arc<ComponentRegistry> {
    a.state.registry.clone()
}

/// `ScheduleTrigger-1 --trigger_event--> ChatOutput-1`.
fn schedule_flow(r: &Arc<ComponentRegistry>, cron: &str, share: bool) -> Value {
    Fb::new(r)
        .node("ScheduleTrigger-1", "ScheduleTrigger")
        .val("ScheduleTrigger-1", "cron_expression", json!(cron))
        .val("ScheduleTrigger-1", "share_session", json!(share))
        .node("ChatOutput-1", "ChatOutput")
        .edge("ScheduleTrigger-1", "trigger_event", "ChatOutput-1", "input_value")
        .data()
}

/// `InboundWebhookTrigger-1 --trigger_event--> ChatOutput-1`.
fn webhook_flow(r: &Arc<ComponentRegistry>) -> Value {
    Fb::new(r).node("InboundWebhookTrigger-1", "InboundWebhookTrigger").node("ChatOutput-1", "ChatOutput").edge("InboundWebhookTrigger-1", "trigger_event", "ChatOutput-1", "input_value").data()
}

async fn create_flow(a: &App, t: &Tok, name: &str, data: Value) -> String {
    let r = call(a, t, Method::POST, "/api/v1/flows/", Some(json!({"name": name, "data": data}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    r.json()["id"].as_str().unwrap().to_owned()
}

async fn triggers_of(a: &App, t: &Tok, flow: &str) -> Vec<Value> {
    let r = call(a, t, Method::GET, &format!("/api/v1/triggers?flow_id={flow}"), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r.json().as_array().unwrap().clone()
}

async fn events_of(a: &App, t: &Tok, trigger: &str) -> Vec<Value> {
    let r = call(a, t, Method::GET, &format!("/api/v1/triggers/{trigger}/events"), None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r.json().as_array().unwrap().clone()
}

fn store(a: &App) -> &dyn TriggerStore {
    a.state.store.triggers().unwrap()
}

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

/// Run dispatcher passes until the event reaches a terminal state.
async fn settle(a: &App, t: &Tok, trigger: &str, event: &str, now: DateTime<Utc>) -> Value {
    for _ in 0..200 {
        dispatch_pass(&a.state, "test-dispatcher", now).await.unwrap();
        let ev = events_of(a, t, trigger).await.into_iter().find(|e| e["id"] == event).unwrap();
        if ["completed", "failed", "dead"].contains(&ev["state"].as_str().unwrap()) {
            return ev;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("event {event} never settled");
}

#[tokio::test]
async fn flow_saves_reconcile_trigger_rows() {
    let a = builtin_app().await;
    let t = admin(&a).await;
    let r = reg(&a);
    let flow = create_flow(&a, &t, "sched", schedule_flow(&r, "*/5 * * * *", false)).await;
    let rows = triggers_of(&a, &t, &flow).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["kind"], "schedule");
    assert_eq!(row["state"], "pending", "appearing on a canvas does not arm");
    assert_eq!(row["node_id"], "ScheduleTrigger-1");
    assert_eq!(row["name"], "Schedule */5 * * * *");
    assert_eq!(row["config"], json!({"cron": "*/5 * * * *", "timezone": "UTC", "catchup_policy": "coalesce", "share_session": false}));
    assert_eq!(row["session_policy"], "per_event");
    assert_eq!(row["binding_target"], "flow");
    let id = row["id"].as_str().unwrap().to_owned();

    // editing the node updates the same row; an armed trigger stays armed
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/enable"), None).await.status, StatusCode::OK);
    let r2 = call(&a, &t, Method::PATCH, &format!("/api/v1/flows/{flow}"), Some(json!({"data": schedule_flow(&r, "0 9 * * MON-FRI", true)}))).await;
    assert_eq!(r2.status, StatusCode::OK, "{}", r2.text());
    let rows = triggers_of(&a, &t, &flow).await;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0]["id"].as_str().unwrap(), rows[0]["state"].as_str().unwrap()), (id.as_str(), "active"));
    assert_eq!(rows[0]["config"]["cron"], "0 9 * * MON-FRI");
    assert_eq!(rows[0]["session_policy"], "shared");

    // an invalid schedule takes the armed trigger out of service, fixing it puts it back
    call(&a, &t, Method::PATCH, &format!("/api/v1/flows/{flow}"), Some(json!({"data": schedule_flow(&r, "not a cron", false)}))).await;
    let row = &triggers_of(&a, &t, &flow).await[0];
    assert_eq!(row["state"], "error");
    assert!(row["last_error"].as_str().unwrap().contains("cron"), "{row}");
    call(&a, &t, Method::PATCH, &format!("/api/v1/flows/{flow}"), Some(json!({"data": schedule_flow(&r, "0 9 * * *", false)}))).await;
    let row = &triggers_of(&a, &t, &flow).await[0];
    assert_eq!((row["state"].as_str(), row["last_error"].as_str()), (Some("active"), None));

    // removing the node pauses the trigger (its history survives)
    call(&a, &t, Method::PATCH, &format!("/api/v1/flows/{flow}"), Some(json!({"data": {"nodes": [], "edges": []}}))).await;
    let row = &triggers_of(&a, &t, &flow).await[0];
    assert_eq!(row["state"], "paused");
    assert_eq!(row["last_error"], "trigger node removed from the flow");

    // a webhook node reconciles to an inbound_webhook trigger
    let wf = create_flow(&a, &t, "hook", webhook_flow(&r)).await;
    let row = &triggers_of(&a, &t, &wf).await[0];
    assert_eq!((row["kind"].as_str(), row["name"].as_str()), (Some("inbound_webhook"), Some("Inbound Webhook")));
    assert_eq!(row["config"], json!({"share_session": false}));
}

#[tokio::test]
async fn scheduler_fires_a_due_trigger_and_the_flow_runs() {
    let a = builtin_app().await;
    let t = admin(&a).await;
    let r = reg(&a);
    let flow = create_flow(&a, &t, "minutely", schedule_flow(&r, "* * * * *", false)).await;
    let id = triggers_of(&a, &t, &flow).await[0]["id"].as_str().unwrap().to_owned();
    let t0 = at("2030-01-01T10:00:30Z");

    // a pending trigger is not scheduled
    assert_eq!(scheduler_tick(&a.state, t0).await.unwrap(), 0);
    assert!(store(&a).get_trigger_global(&id).await.unwrap().unwrap().next_fire_at.is_none());
    let en = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/enable"), None).await;
    assert_eq!((en.status, en.json()["state"].as_str()), (StatusCode::OK, Some("active")));

    // first sight arms without firing
    assert_eq!(scheduler_tick(&a.state, t0).await.unwrap(), 0);
    let row = call(&a, &t, Method::GET, &format!("/api/v1/triggers/{id}"), None).await.json();
    assert_eq!(row["next_fire_at"], "2030-01-01T10:01:00.000Z");
    assert_eq!(scheduler_tick(&a.state, at("2030-01-01T10:00:59Z")).await.unwrap(), 0, "not due yet");

    // due: one event, and a repeated pass over the same window records nothing more
    let t1 = at("2030-01-01T10:01:02Z");
    assert_eq!(scheduler_tick(&a.state, t1).await.unwrap(), 1);
    let evs = events_of(&a, &t, &id).await;
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["dedupe_key"], "tick:2030-01-01T10:01:00+00:00");
    assert_eq!(evs[0]["payload"], json!({"scheduled_at": "2030-01-01T10:01:00+00:00", "cron": "* * * * *", "timezone": "UTC"}));
    store(&a).update_trigger(&{
        let mut row = store(&a).get_trigger_global(&id).await.unwrap().unwrap();
        row.next_fire_at = Some("2030-01-01T10:01:00.000Z".into());
        row
    })
    .await
    .unwrap();
    assert_eq!(scheduler_tick(&a.state, t1).await.unwrap(), 0, "the tick is deduplicated by its instant");

    // the dispatcher runs the flow with the event injected into the trigger node
    let ev_id = evs[0]["id"].as_str().unwrap().to_owned();
    let ev = settle(&a, &t, &id, &ev_id, t1).await;
    assert_eq!(ev["state"], "completed", "{ev}");
    assert_eq!(ev["session_id"], format!("trigger:{id}:{ev_id}"), "per_event session");
    let job = ev["job_id"].as_str().unwrap();
    let status = call(&a, &t, Method::GET, &format!("/api/v2/workflows?job_id={job}"), None).await;
    assert_eq!(status.status, StatusCode::OK);
    let body = status.json();
    assert_eq!(body["status"], "completed", "{body}");
    let out = body["outputs"]["ChatOutput-1"]["content"].to_string();
    assert!(out.contains("scheduled_at") && out.contains(&ev_id), "the trigger node received the event: {out}");
    let row = call(&a, &t, Method::GET, &format!("/api/v1/triggers/{id}"), None).await.json();
    assert_eq!(row["last_fired_at"], "2030-01-01T10:01:02.000Z");

    // coalesce after downtime: one event for the latest instant, the rest reported as missed
    let t2 = at("2030-01-01T10:05:10Z");
    assert_eq!(scheduler_tick(&a.state, t2).await.unwrap(), 1);
    let latest = &events_of(&a, &t, &id).await[0];
    assert_eq!(latest["payload"]["scheduled_at"], "2030-01-01T10:05:00+00:00");
    assert_eq!(latest["payload"]["missed_ticks"], json!(["2030-01-01T10:02:00+00:00", "2030-01-01T10:03:00+00:00", "2030-01-01T10:04:00+00:00"]));
}

#[tokio::test]
async fn shared_session_and_replay() {
    let a = builtin_app().await;
    let t = admin(&a).await;
    let r = reg(&a);
    let flow = create_flow(&a, &t, "shared", schedule_flow(&r, "0 8 * * *", true)).await;
    let id = triggers_of(&a, &t, &flow).await[0]["id"].as_str().unwrap().to_owned();
    let test = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/test"), Some(json!({"payload": {"hello": "world"}}))).await;
    assert_eq!(test.status, StatusCode::ACCEPTED, "{}", test.text());
    let ev = test.json();
    assert_eq!(ev["payload"], json!({"hello": "world", "test": true}));
    assert!(ev["dedupe_key"].as_str().unwrap().starts_with("test:"));
    let now = Utc::now();
    let done = settle(&a, &t, &id, ev["id"].as_str().unwrap(), now).await;
    assert_eq!((done["state"].as_str(), done["session_id"].as_str()), (Some("completed"), Some(format!("trigger:{id}").as_str())));

    let rp = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/replay"), Some(json!({"event_id": ev["id"]}))).await;
    assert_eq!(rp.status, StatusCode::ACCEPTED, "{}", rp.text());
    let replay = rp.json();
    assert_eq!(replay["replay_of_event_id"], ev["id"]);
    assert_eq!(replay["payload"], ev["payload"]);
    assert_ne!(replay["id"], ev["id"]);
    assert_eq!(settle(&a, &t, &id, replay["id"].as_str().unwrap(), Utc::now()).await["state"], "completed");
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/replay"), Some(json!({"event_id": "nope"}))).await.status, StatusCode::NOT_FOUND);
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/replay"), Some(json!({"event_id": ev["id"], "x": 1}))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn ingress_requires_a_valid_signature_and_deduplicates() {
    let a = builtin_app().await;
    let t = admin(&a).await;
    let r = reg(&a);
    let flow = create_flow(&a, &t, "hook", webhook_flow(&r)).await;
    let id = triggers_of(&a, &t, &flow).await[0]["id"].as_str().unwrap().to_owned();

    let info = call(&a, &t, Method::GET, &format!("/api/v1/triggers/{id}/ingress"), None).await.json();
    assert_eq!(info, json!({"trigger_id": id, "public_id": null, "ingress_url": null, "has_signing_secret": false}));
    let minted = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/signing-secret"), None).await;
    assert_eq!(minted.status, StatusCode::OK, "{}", minted.text());
    let minted = minted.json();
    let secret = minted["signing_secret"].as_str().unwrap().to_owned();
    let public_id = minted["public_id"].as_str().unwrap().to_owned();
    let path = format!("/api/v1/triggers/ingress/webhook/{public_id}");
    assert!(minted["ingress_url"].as_str().unwrap().ends_with(&path));
    let info = call(&a, &t, Method::GET, &format!("/api/v1/triggers/{id}/ingress"), None).await.json();
    assert_eq!(info["has_signing_secret"], true);
    assert!(info.get("signing_secret").is_none(), "the secret is shown once");

    // anonymous deliveries (no auto-login here): every refusal is the same 404
    let body = br#"{"order": 42}"#;
    let post = |headers: Vec<(String, String)>, uri: String, body: Vec<u8>| {
        let mut b = Request::builder().method(Method::POST).uri(uri).header("content-type", "application/json");
        for (k, v) in headers {
            b = b.header(k, v);
        }
        b.body(Body::from(body)).unwrap()
    };
    let now = Utc::now().timestamp();
    let good = vec![("X-Langflow-Signature".to_owned(), ingress::sign_webhook_payload(&secret, now, body)), ("X-Langflow-Timestamp".to_owned(), now.to_string())];
    for (headers, uri) in [
        (vec![], path.clone()),
        (vec![("X-Langflow-Signature".to_owned(), ingress::sign_webhook_payload("wrong", now, body)), ("X-Langflow-Timestamp".to_owned(), now.to_string())], path.clone()),
        (vec![("X-Langflow-Signature".to_owned(), ingress::sign_webhook_payload(&secret, now - 3600, body)), ("X-Langflow-Timestamp".to_owned(), (now - 3600).to_string())], path.clone()),
        (good.clone(), "/api/v1/triggers/ingress/webhook/unknown-public-id".to_owned()),
        (good.clone(), format!("/api/v1/triggers/ingress/slack/{public_id}")),
    ] {
        let resp = a.send(post(headers, uri, body.to_vec())).await;
        assert_eq!((resp.status, resp.json()), (StatusCode::NOT_FOUND, json!({"detail": "Not found"})));
    }
    let ok = a.send(post(good.clone(), path.clone(), body.to_vec())).await;
    assert_eq!(ok.status, StatusCode::ACCEPTED, "{}", ok.text());
    let event_id = ok.json()["event_id"].as_str().unwrap().to_owned();
    // a redelivery of the same bytes is the same event (and still a 2xx)
    let again = a.send(post(good.clone(), path.clone(), body.to_vec())).await;
    assert_eq!((again.status, again.json()["event_id"].as_str()), (StatusCode::ACCEPTED, Some(event_id.as_str())));
    // the spec's body signature with an Idempotency-Key: two bodies, one key, one event
    let keyed = |b: &[u8]| vec![("X-Signature".to_owned(), ingress::sign_body(&secret, b)), ("Idempotency-Key".to_owned(), "order-43".to_owned())];
    let k1 = a.send(post(keyed(br#"{"order": 43}"#), path.clone(), br#"{"order": 43}"#.to_vec())).await;
    let k2 = a.send(post(keyed(br#"{"order": 43, "retry": 1}"#), path.clone(), br#"{"order": 43, "retry": 1}"#.to_vec())).await;
    assert_eq!(k1.status, StatusCode::ACCEPTED);
    assert_eq!(k1.json()["event_id"], k2.json()["event_id"]);
    let evs = events_of(&a, &t, &id).await;
    assert_eq!(evs.len(), 2);
    let first = evs.iter().find(|e| e["id"] == event_id.as_str()).unwrap();
    assert_eq!(first["payload"], json!({"provider": "webhook", "delivery": {"order": 42}}));
    assert_eq!(evs.iter().find(|e| e["id"] != event_id.as_str()).unwrap()["dedupe_key"], "ingress:webhook:idem:order-43");

    // the run sees the delivery
    let done = settle(&a, &t, &id, &event_id, Utc::now()).await;
    assert_eq!(done["state"], "completed", "{done}");

    // rotation keeps the address and retires the old secret at once
    let rotated = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/signing-secret"), None).await.json();
    assert_eq!(rotated["public_id"], public_id.as_str());
    let other = br#"{"order": 44}"#;
    let stale = vec![("X-Langflow-Signature".to_owned(), ingress::sign_webhook_payload(&secret, now, other)), ("X-Langflow-Timestamp".to_owned(), now.to_string())];
    assert_eq!(a.send(post(stale, path.clone(), other.to_vec())).await.status, StatusCode::NOT_FOUND);
    let fresh = rotated["signing_secret"].as_str().unwrap();
    let signed = vec![("X-Langflow-Signature".to_owned(), ingress::sign_webhook_payload(fresh, now, other)), ("X-Langflow-Timestamp".to_owned(), now.to_string())];
    assert_eq!(a.send(post(signed.clone(), path.clone(), other.to_vec())).await.status, StatusCode::ACCEPTED);

    // a paused trigger accepts nothing
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/disable"), None).await.json()["state"], "paused");
    let body3 = br#"{"order": 45}"#;
    let s3 = vec![("X-Langflow-Signature".to_owned(), ingress::sign_webhook_payload(fresh, now, body3)), ("X-Langflow-Timestamp".to_owned(), now.to_string())];
    assert_eq!(a.send(post(s3, path.clone(), body3.to_vec())).await.status, StatusCode::NOT_FOUND);

    // schedule triggers have no ingress
    let sf = create_flow(&a, &t, "sched", schedule_flow(&r, "0 8 * * *", false)).await;
    let sid = triggers_of(&a, &t, &sf).await[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(call(&a, &t, Method::GET, &format!("/api/v1/triggers/{sid}/ingress"), None).await.status, StatusCode::CONFLICT);
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{sid}/signing-secret"), None).await.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn failed_starts_retry_with_backoff_then_dead() {
    let a = builtin_app().await;
    let t = admin(&a).await;
    // a flow without data cannot start
    let r = call(&a, &t, Method::POST, "/api/v1/flows/", Some(json!({"name": "empty"}))).await;
    let flow = r.json()["id"].as_str().unwrap().to_owned();
    let c = call(&a, &t, Method::POST, "/api/v1/triggers", Some(json!({"flow_id": flow, "name": "api hook", "kind": "inbound_webhook", "max_attempts": 3}))).await;
    assert_eq!(c.status, StatusCode::CREATED, "{}", c.text());
    let id = c.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(c.json()["node_id"], Value::Null);
    let ev = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/test"), None).await.json();
    let t0 = Utc::now();
    assert_eq!(dispatch_pass(&a.state, "d", t0).await.unwrap(), 0);
    let e = &events_of(&a, &t, &id).await[0];
    assert_eq!((e["state"].as_str(), e["attempt"].as_i64()), (Some("pending"), Some(1)));
    assert!(e["error"].as_str().unwrap().starts_with("submit_failed"), "{e}");
    let retry_at = DateTime::parse_from_rfc3339(e["available_at"].as_str().unwrap()).unwrap().with_timezone(&Utc);
    // timestamps are stored with millisecond precision
    assert!((4_990..=5_000).contains(&(retry_at - t0).num_milliseconds()), "first backoff: {}", (retry_at - t0).num_milliseconds());
    // not claimable before its backoff ends
    dispatch_pass(&a.state, "d", t0 + Duration::seconds(4)).await.unwrap();
    assert_eq!(events_of(&a, &t, &id).await[0]["attempt"], 1);
    dispatch_pass(&a.state, "d", t0 + Duration::seconds(6)).await.unwrap();
    let e = &events_of(&a, &t, &id).await[0];
    assert_eq!((e["state"].as_str(), e["attempt"].as_i64()), (Some("pending"), Some(2)));
    dispatch_pass(&a.state, "d", t0 + Duration::seconds(30)).await.unwrap();
    let e = &events_of(&a, &t, &id).await[0];
    assert_eq!((e["state"].as_str(), e["attempt"].as_i64(), e["id"].as_str()), (Some("dead"), Some(3), ev["id"].as_str()));
    // dead rows stay dead
    dispatch_pass(&a.state, "d", t0 + Duration::seconds(3600)).await.unwrap();
    assert_eq!(events_of(&a, &t, &id).await[0]["state"], "dead");
}

#[tokio::test]
async fn expired_leases_are_retried_and_concurrency_is_capped() {
    let a = builtin_app().await;
    let t = admin(&a).await;
    let r = reg(&a);
    let flow = create_flow(&a, &t, "hook", webhook_flow(&r)).await;
    let id = triggers_of(&a, &t, &flow).await[0]["id"].as_str().unwrap().to_owned();
    for _ in 0..2 {
        call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/test"), None).await;
    }
    let t0 = Utc::now();
    // a dispatcher that dies after claiming: the lease (60 s) expires and the row goes back to the queue
    let fmt = |d: DateTime<Utc>| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let claimed = store(&a).claim_trigger_events("dead-dispatcher", &fmt(t0), &fmt(t0 + Duration::seconds(60)), 25).await.unwrap();
    assert_eq!(claimed.len(), 1, "concurrency_limit 1: one in flight");
    assert_eq!(store(&a).claim_trigger_events("other", &fmt(t0), &fmt(t0 + Duration::seconds(60)), 25).await.unwrap().len(), 0);
    dispatch_pass(&a.state, "live", t0 + Duration::seconds(30)).await.unwrap();
    let held = events_of(&a, &t, &id).await.into_iter().find(|e| e["id"] == claimed[0].id.as_str()).unwrap();
    assert_eq!(held["state"], "claimed", "lease still valid");
    dispatch_pass(&a.state, "live", t0 + Duration::seconds(61)).await.unwrap();
    let back = events_of(&a, &t, &id).await.into_iter().find(|e| e["id"] == claimed[0].id.as_str()).unwrap();
    assert_eq!((back["state"].as_str(), back["attempt"].as_i64(), back["error"].as_str()), (Some("pending"), Some(1), Some("lease_expired")));
    // the same pass started the other event (the slot was free); let it finish
    let other = events_of(&a, &t, &id).await.into_iter().find(|e| e["id"] != claimed[0].id.as_str()).unwrap();
    assert_eq!(other["state"], "dispatched");
    assert_eq!(settle(&a, &t, &id, other["id"].as_str().unwrap(), t0 + Duration::seconds(61)).await["state"], "completed");
    // raising the cap lets two run at once: the retried event (due at +66 s) and a new one
    assert_eq!(call(&a, &t, Method::PATCH, &format!("/api/v1/triggers/{id}"), Some(json!({"concurrency_limit": 2}))).await.status, StatusCode::OK);
    call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/test"), None).await;
    assert_eq!(dispatch_pass(&a.state, "live", t0 + Duration::seconds(120)).await.unwrap(), 2);
}

#[tokio::test]
async fn owner_api_validation_enable_disable_and_pin() {
    let a = builtin_app().await;
    let t = admin(&a).await;
    let r = reg(&a);
    let flow = create_flow(&a, &t, "f", schedule_flow(&r, "0 8 * * *", false)).await;
    let base = json!({"flow_id": flow, "name": "api", "kind": "schedule"});
    let mk = |extra: Value| {
        let mut b = base.clone();
        b.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        b
    };
    for (bad, why) in [
        (mk(json!({"config": {"cron": "bad"}})), "invalid cron"),
        (mk(json!({"kind": "Bad Kind"})), "kind pattern"),
        (mk(json!({"concurrency_limit": 0})), "limit range"),
        (mk(json!({"max_attempts": 21})), "attempts range"),
        (mk(json!({"surprise": 1})), "extra field"),
        (mk(json!({"kind": "slack.message"})), "canvas-only kind"),
        (mk(json!({"binding_target": "deployment"})), "deployments unsupported"),
        (mk(json!({"state": "active"})), "an active schedule needs a valid config"),
        (json!({"name": "x", "kind": "schedule"}), "flow_id required"),
    ] {
        assert_eq!(call(&a, &t, Method::POST, "/api/v1/triggers", Some(bad)).await.status, StatusCode::UNPROCESSABLE_ENTITY, "{why}");
    }
    let c = call(&a, &t, Method::POST, "/api/v1/triggers", Some(mk(json!({"config": {"cron": "*/10 * * * *", "timezone": "Europe/Lisbon"}, "session_policy": "shared"})))).await;
    assert_eq!(c.status, StatusCode::CREATED, "{}", c.text());
    let id = c.json()["id"].as_str().unwrap().to_owned();
    assert_eq!(c.json()["config"]["catchup_policy"], "coalesce");
    assert_eq!(triggers_of(&a, &t, &flow).await.len(), 2);

    // PATCH: null for a required field is refused, partial updates leave the rest alone
    assert_eq!(call(&a, &t, Method::PATCH, &format!("/api/v1/triggers/{id}"), Some(json!({"name": null}))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(call(&a, &t, Method::PATCH, &format!("/api/v1/triggers/{id}"), Some(json!({"config": {"cron": "61 * * * *"}}))).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    let p = call(&a, &t, Method::PATCH, &format!("/api/v1/triggers/{id}"), Some(json!({"name": "renamed", "max_attempts": 2}))).await.json();
    assert_eq!((p["name"].as_str(), p["max_attempts"].as_i64(), p["session_policy"].as_str()), (Some("renamed"), Some(2), Some("shared")));

    // enable / disable
    let e = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/enable"), None).await.json();
    assert_eq!(e["state"], "active");
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/disable"), None).await.json()["state"], "paused");
    // a paused trigger's queued events are retired, not run later
    let ev = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/test"), None).await.json();
    dispatch_pass(&a.state, "d", Utc::now()).await.unwrap();
    let ev = events_of(&a, &t, &id).await.into_iter().find(|x| x["id"] == ev["id"]).unwrap();
    assert_eq!((ev["state"].as_str(), ev["error"].as_str()), (Some("failed"), Some("trigger_paused")));
    // enabling a trigger whose schedule broke is a conflict
    let broken = call(&a, &t, Method::POST, "/api/v1/triggers", Some(mk(json!({"kind": "schedule", "name": "empty config"})))).await.json();
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{}/enable", broken["id"].as_str().unwrap()), None).await.status, StatusCode::CONFLICT);
    // dead triggers cannot be enabled, disabled or tested
    let dead = call(&a, &t, Method::POST, "/api/v1/triggers", Some(mk(json!({"kind": "inbound_webhook", "state": "dead"})))).await.json();
    let did = dead["id"].as_str().unwrap();
    for action in ["enable", "disable", "test"] {
        assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{did}/{action}"), None).await.status, StatusCode::CONFLICT, "{action}");
    }

    // pin to a version of this flow, unpin with null
    let v = call(&a, &t, Method::POST, &format!("/api/v1/flows/{flow}/versions"), Some(json!({"description": "v1"}))).await;
    assert_eq!(v.status, StatusCode::CREATED, "{}", v.text());
    let vid = v.json()["id"].as_str().unwrap().to_owned();
    let pinned = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/pin"), Some(json!({"flow_version_id": vid}))).await;
    assert_eq!((pinned.status, pinned.json()["flow_version_id"].as_str()), (StatusCode::OK, Some(vid.as_str())));
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/pin"), Some(json!({"flow_version_id": "missing"}))).await.status, StatusCode::NOT_FOUND);
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/pin"), Some(json!({}))).await.status, StatusCode::UNPROCESSABLE_ENTITY, "an empty body must not unpin");
    assert_eq!(call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/pin"), Some(json!({"flow_version_id": null}))).await.json()["flow_version_id"], Value::Null);

    // list validation and delete
    assert_eq!(call(&a, &t, Method::GET, "/api/v1/triggers", None).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(call(&a, &t, Method::GET, &format!("/api/v1/triggers?flow_id={flow}&limit=500"), None).await.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(call(&a, &t, Method::DELETE, &format!("/api/v1/triggers/{id}"), None).await.status, StatusCode::NO_CONTENT);
    assert_eq!(call(&a, &t, Method::GET, &format!("/api/v1/triggers/{id}"), None).await.status, StatusCode::NOT_FOUND);
    assert!(store(&a).list_trigger_events(&id, 50, 0).await.unwrap().is_empty(), "the ledger goes with the trigger");
}

#[tokio::test]
async fn triggers_are_isolated_between_users_and_follow_their_flow() {
    let a = builtin_app().await;
    let admin_t = admin(&a).await;
    let bob = new_user(&a, &admin_t, "bob").await;
    let r = reg(&a);
    let flow = create_flow(&a, &admin_t, "mine", webhook_flow(&r)).await;
    let id = triggers_of(&a, &admin_t, &flow).await[0]["id"].as_str().unwrap().to_owned();
    let ev = call(&a, &admin_t, Method::POST, &format!("/api/v1/triggers/{id}/test"), None).await.json();
    for (m, uri, body) in [
        (Method::GET, format!("/api/v1/triggers?flow_id={flow}"), None),
        (Method::GET, format!("/api/v1/triggers/{id}"), None),
        (Method::PATCH, format!("/api/v1/triggers/{id}"), Some(json!({"name": "stolen"}))),
        (Method::DELETE, format!("/api/v1/triggers/{id}"), None),
        (Method::POST, format!("/api/v1/triggers/{id}/enable"), None),
        (Method::POST, format!("/api/v1/triggers/{id}/disable"), None),
        (Method::POST, format!("/api/v1/triggers/{id}/pin"), Some(json!({"flow_version_id": null}))),
        (Method::GET, format!("/api/v1/triggers/{id}/events"), None),
        (Method::POST, format!("/api/v1/triggers/{id}/replay"), Some(json!({"event_id": ev["id"]}))),
        (Method::POST, format!("/api/v1/triggers/{id}/test"), None),
        (Method::GET, format!("/api/v1/triggers/{id}/ingress"), None),
        (Method::POST, format!("/api/v1/triggers/{id}/signing-secret"), None),
        (Method::POST, "/api/v1/triggers".to_owned(), Some(json!({"flow_id": flow, "name": "x", "kind": "inbound_webhook"}))),
    ] {
        let resp = call(&a, &bob, m.clone(), &uri, body).await;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "{m} {uri}: {}", resp.text());
    }
    assert_eq!(call(&a, &admin_t, Method::GET, &format!("/api/v1/triggers/{id}"), None).await.json()["name"], "Inbound Webhook");
    // anonymous callers are refused by the owner API
    assert_eq!(a.get(&format!("/api/v1/triggers/{id}")).await.status, StatusCode::UNAUTHORIZED);

    // deleting the flow deletes its triggers and their ledger
    assert_eq!(call(&a, &admin_t, Method::DELETE, &format!("/api/v1/flows/{flow}"), None).await.status, StatusCode::OK);
    assert!(store(&a).get_trigger_global(&id).await.unwrap().is_none());
    assert!(store(&a).list_trigger_events(&id, 50, 0).await.unwrap().is_empty());
    // and deleting a user removes theirs
    let bob_flow = create_flow(&a, &bob, "bobs", webhook_flow(&r)).await;
    let bob_trigger = triggers_of(&a, &bob, &bob_flow).await[0]["id"].as_str().unwrap().to_owned();
    let me = call(&a, &bob, Method::GET, "/api/v1/users/whoami", None).await.json();
    assert_eq!(call(&a, &admin_t, Method::DELETE, &format!("/api/v1/users/{}", me["id"].as_str().unwrap()), None).await.status, StatusCode::ACCEPTED);
    assert!(store(&a).get_trigger_global(&bob_trigger).await.unwrap().is_none());
}

#[tokio::test]
async fn trigger_migration_applies_on_an_existing_v5_database() {
    let dir = tempfile::tempdir().unwrap();
    let loc = DatabaseLocation::File(dir.path().join("flow.db"));
    let old = SqliteStore::open_to_version(&loc, 5).await.unwrap();
    assert_eq!(old.applied_migrations().await.unwrap(), 5);
    assert!(old.triggers().unwrap().list_triggers_in_state("schedule", "active").await.is_err(), "no trigger table yet");
    sqlx::query("INSERT INTO flow (id, name, data, updated_at, user_id, version_token) VALUES ('f1', 'old flow', '{}', '2024-01-01T00:00:00.000Z', 'u1', 'tok')").execute(old.writer_pool()).await.unwrap();
    old.close().await;

    let s = SqliteStore::open(&loc).await.unwrap();
    assert!(s.applied_migrations().await.unwrap() >= 6);
    assert!(s.get_flow("u1", "f1").await.unwrap().is_some(), "existing rows survive");
    let ts = s.triggers().unwrap();
    let row = weftra_server::triggers::TriggerRow {
        id: "t1".into(),
        flow_id: "f1".into(),
        user_id: "u1".into(),
        name: "n".into(),
        kind: "schedule".into(),
        provider: None,
        node_id: Some("ScheduleTrigger-1".into()),
        config: json!({"cron": "* * * * *"}),
        state: "active".into(),
        session_policy: "per_event".into(),
        concurrency_limit: 1,
        max_attempts: 5,
        public_id: None,
        signing_secret_encrypted: None,
        next_fire_at: None,
        last_fired_at: None,
        last_error: None,
        pinned_version_id: None,
        created_at: "2024-01-01T00:00:00.000Z".into(),
        updated_at: "2024-01-01T00:00:00.000Z".into(),
    };
    ts.create_trigger(&row).await.unwrap();
    let mut dup = row.clone();
    dup.id = "t2".into();
    assert!(ts.create_trigger(&dup).await.is_err(), "one trigger per (flow, node)");
    let ev = weftra_server::triggers::TriggerEventRow::new("t1", "tick:x", json!({}), "2024-01-01T00:00:00.000Z");
    assert!(ts.append_trigger_event(&ev).await.unwrap().1);
    let mut again = ev.clone();
    again.id = "other".into();
    let (stored, created) = ts.append_trigger_event(&again).await.unwrap();
    assert_eq!((stored.id.as_str(), created), (ev.id.as_str(), false), "deduplicated by (trigger, key)");
    assert!(s.delete_user("u1").await.is_ok());
    assert!(ts.get_trigger_global("t1").await.unwrap().is_none(), "deleting the owner's flows cascades");
    assert!(ts.list_trigger_events("t1", 10, 0).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_background_worker_dispatches_and_stops_cleanly() {
    use weftra_server::triggers::{TriggerSettings, TriggerWorker};
    // on a file database: claims, guarded updates and trigger writes go through the single writer
    let a = builtin_app_with(true).await;
    let t = admin(&a).await;
    let r = reg(&a);
    let flow = create_flow(&a, &t, "hook", webhook_flow(&r)).await;
    let id = triggers_of(&a, &t, &flow).await[0]["id"].as_str().unwrap().to_owned();
    // a schedule trigger on the same database: the loop arms it (writes its cursor)
    let sf = create_flow(&a, &t, "sched", schedule_flow(&r, "0 8 * * *", false)).await;
    let sid = triggers_of(&a, &t, &sf).await[0]["id"].as_str().unwrap().to_owned();
    call(&a, &t, Method::POST, &format!("/api/v1/triggers/{sid}/enable"), None).await;
    let settings = TriggerSettings { poll_interval: std::time::Duration::from_millis(20), ..Default::default() };
    let worker = TriggerWorker::start_with(&a.state, settings.clone());
    assert!(worker.running());
    let ev = call(&a, &t, Method::POST, &format!("/api/v1/triggers/{id}/test"), None).await.json();
    let mut state = String::new();
    for _ in 0..200 {
        state = events_of(&a, &t, &id).await.into_iter().find(|e| e["id"] == ev["id"]).unwrap()["state"].as_str().unwrap().to_owned();
        if state == "completed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(state, "completed", "the loop claimed, ran and closed the event");
    assert!(call(&a, &t, Method::GET, &format!("/api/v1/triggers/{sid}"), None).await.json()["next_fire_at"].is_string(), "the scheduler armed the schedule");
    tokio::time::timeout(std::time::Duration::from_secs(5), worker.stop()).await.expect("stop returns promptly");
    // a disabled worker starts nothing
    let off = TriggerWorker::start_with(&a.state, TriggerSettings { enabled: false, ..settings });
    assert!(!off.running());
    off.stop().await;
}

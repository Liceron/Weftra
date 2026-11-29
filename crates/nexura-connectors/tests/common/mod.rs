#![allow(dead_code)]
//! Shared test harness: mock transport, in-memory credentials, recording sleeper, fixed clock.

use std::sync::Arc;

use nexura_connectors::env::{FixedClock, RecordingSleeper};
use nexura_connectors::{invoke, Connector, ConnectorConfig, ConnectorEnv, InvokeContext, Outcome, StaticCredentials};
use nexura_core::http::{HttpRequest, MockTransport};
use serde_json::{json, Value};

pub const NOW: f64 = 1_700_000_000.0;

pub struct H {
    pub mock: MockTransport,
    pub creds: Arc<StaticCredentials>,
    pub sleeper: Arc<RecordingSleeper>,
    pub clock: Arc<FixedClock>,
    pub env: ConnectorEnv,
}

pub fn harness(cred_type: &str, secret: &str) -> H {
    harness_with(cred_type, secret, &[])
}

pub fn harness_with(cred_type: &str, secret: &str, allowed: &[&str]) -> H {
    let mock = MockTransport::new();
    let creds = Arc::new(StaticCredentials::new().with("cred1", cred_type, secret));
    let sleeper = Arc::new(RecordingSleeper::default());
    let clock = Arc::new(FixedClock::new(NOW));
    let env = ConnectorEnv::new(creds.clone())
        .with_transport(mock.clone().arc())
        .with_sleeper(sleeper.clone())
        .with_clock(clock.clone())
        .with_allowed_hosts(allowed.iter().copied());
    H { mock, creds, sleeper, clock, env }
}

pub fn ctx(approved: bool) -> InvokeContext {
    InvokeContext { approval_granted: approved, idempotency_key: Some("idem-1".into()), ..Default::default() }
}

pub fn cfg() -> ConnectorConfig {
    ConnectorConfig::with_ref("cred1")
}

pub async fn run(h: &H, c: &dyn Connector, cfg: &ConnectorConfig, op: &str, params: Value, approved: bool) -> Outcome {
    invoke(c, &h.env, cfg, &ctx(approved), &json!({"operation": op, "params": params})).await
}

pub fn ok(o: Outcome) -> Value {
    match o {
        Outcome::Success { outputs, .. } => outputs,
        other => panic!("expected success, got {other:?}"),
    }
}

pub fn fail_code(o: Outcome) -> (String, String) {
    match o {
        Outcome::Failure { code, message, .. } => (code.as_str().to_string(), message),
        other => panic!("expected failure, got {other:?}"),
    }
}

pub fn only_request(h: &H) -> HttpRequest {
    let r = h.mock.requests();
    assert_eq!(r.len(), 1, "expected exactly one request, got {r:?}");
    r[0].clone()
}

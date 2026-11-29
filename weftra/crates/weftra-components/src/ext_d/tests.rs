//! Behaviour tests of the slice (d) components: every vendor call goes through `MockTransport`; request URL, method,
//! headers and body are asserted and the response is mapped to Langflow's output shape.

use indexmap::IndexMap;
use nexura_core::http::{HttpRequest, MockResponse, MockTransport};
use weftra_core::value::{Secret, Table};
use weftra_core::{ComponentContext, ComponentError, FlowValue};
use serde_json::{json, Value};

use crate::{builtin_registry, BuiltinOptions};

mod a2a_t;
mod astra_s3_t;
mod connected_t;
mod mcp_t;
mod misc_t;
mod notion_t;
mod scrape_t;
mod search_t;
mod sql_t;

/// Options over a scripted transport (the `MockTransport` handle keeps recording).
pub(super) fn opts(m: &MockTransport) -> BuiltinOptions {
    BuiltinOptions::default().with_transport(m.clone().arc())
}

pub(super) fn secret(s: &str) -> FlowValue {
    FlowValue::Secret(Secret::new(s))
}

/// Build inputs: JSON strings become text, `Secret` values must be passed through [`secret`].
pub(super) fn inp(pairs: Vec<(&str, FlowValue)>) -> IndexMap<String, FlowValue> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

pub(super) fn t(s: &str) -> FlowValue {
    FlowValue::Text(s.to_owned())
}

/// Run one output of component `ty` over `o` with `inputs`.
pub(super) async fn run_with(o: BuiltinOptions, ty: &str, output: &str, inputs: IndexMap<String, FlowValue>) -> Result<FlowValue, ComponentError> {
    let reg = builtin_registry(o);
    let ctx = ComponentContext::standalone(&format!("{ty}-1"), inputs);
    reg.get(ty).unwrap_or_else(|| panic!("{ty} is not registered")).run_output(output, &ctx).await
}

/// Run against a mock transport.
pub(super) async fn run(m: &MockTransport, ty: &str, output: &str, inputs: IndexMap<String, FlowValue>) -> Result<FlowValue, ComponentError> {
    run_with(opts(m), ty, output, inputs).await
}

pub(super) fn table(v: FlowValue) -> Table {
    match v {
        FlowValue::Table(t) => t,
        other => panic!("table expected, got {other:?}"),
    }
}

pub(super) fn list_data(v: FlowValue) -> Vec<weftra_core::value::Data> {
    let FlowValue::List(l) = v else { panic!("list expected, got {v:?}") };
    l.into_iter().map(|x| x.to_data().unwrap()).collect()
}

pub(super) fn data(v: FlowValue) -> weftra_core::value::Data {
    match v {
        FlowValue::Data(d) => d,
        other => panic!("data expected, got {other:?}"),
    }
}

pub(super) fn body(r: &HttpRequest) -> Value {
    r.json_body().unwrap_or_else(|| panic!("no JSON body on {}", r.url))
}

pub(super) fn json_ok(v: Value) -> MockResponse {
    MockResponse::json(200, v)
}

pub(super) fn html_ok(s: &str) -> MockResponse {
    MockResponse::text(200, s).with_header("content-type", "text/html; charset=utf-8")
}

pub(super) fn get(m: &MockTransport, i: usize) -> HttpRequest {
    m.requests().get(i).cloned().unwrap_or_else(|| panic!("no request #{i}; got {}", m.requests().len()))
}

pub(super) use nexura_core::http::Method as M;

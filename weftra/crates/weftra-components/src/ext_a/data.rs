//! Data sources and triggers of slice (a): `MockDataGenerator`, `Webhook`, `InboundWebhookTrigger`,
//! `ScheduleTrigger`.

use async_trait::async_trait;
use chrono::{Duration, Utc};
use weftra_core::value::{Data, Table};
use weftra_core::wire::{FrontendNode, Maybe};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{json, Map, Value};

use crate::options::BuiltinOptions;
use crate::util::*;

const DATA: &[&str] = &["Data", "JSON"];

// ---------------------------------------------------------------------------------------------
// MockDataGenerator
// ---------------------------------------------------------------------------------------------

const LOREM: &[&str] = &[
    "Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip ex ea commodo consequat.",
    "Duis aute irure dolor in reprehenderit in voluptate velit esse cillum dolore eu fugiat nulla pariatur. Excepteur sint occaecat cupidatat non proident, sunt in culpa qui officia deserunt mollit anim id est laborum.",
    "Sed ut perspiciatis unde omnis iste natus error sit voluptatem accusantium doloremque laudantium, totam rem aperiam, eaque ipsa quae ab illo inventore veritatis et quasi architecto beatae vitae dicta sunt explicabo.",
    "Nemo enim ipsam voluptatem quia voluptas sit aspernatur aut odit aut fugit, sed quia consequuntur magni dolores eos qui ratione voluptatem sequi nesciunt.",
    "Neque porro quisquam est, qui dolorem ipsum quia dolor sit amet, consectetur, adipisci velit, sed quia non numquam eius modi tempora incidunt ut labore et dolore magnam aliquam quaerat voluptatem.",
];

fn pick<'a>(rng: &mut StdRng, xs: &[&'a str]) -> &'a str {
    xs[rng.gen_range(0..xs.len())]
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// Seed of a mock generator: stable per vertex and run, so a run is reproducible.
fn seed_for(ctx: &ComponentContext, output: &str) -> u64 {
    let s = format!("{}|{}|{}", ctx.vertex_id, ctx.run_id(), output);
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// The JSON records of the Data output (`records` + `summary`).
pub fn mock_records(rng: &mut StdRng, count: usize) -> Value {
    let companies = ["TechCorp", "DataSystems", "CloudWorks", "InnovateLab", "DigitalFlow", "SmartSolutions", "FutureTech", "NextGen"];
    let departments = ["Engineering", "Sales", "Marketing", "HR", "Finance", "Operations", "Support", "Research"];
    let statuses = ["active", "pending", "completed", "cancelled", "in_progress"];
    let categories = ["A", "B", "C", "D"];
    let tags = ["important", "urgent", "review", "approved", "draft", "final"];
    let base = Utc::now() - Duration::days(365);
    let mut records = Vec::new();
    for i in 0..count {
        let ntags = rng.gen_range(1..=3);
        records.push(json!({
            "id": format!("REC-{}", 1000 + i),
            "name": format!("Sample Record {}", i + 1),
            "company": pick(rng, &companies),
            "department": pick(rng, &departments),
            "status": pick(rng, &statuses),
            "category": pick(rng, &categories),
            "value": round2(rng.gen_range(100..=10_000) as f64 + rng.gen_range(0..100) as f64 / 100.0),
            "quantity": rng.gen_range(1..=100),
            "rating": (rng.gen_range(0..=40) as f64 / 10.0 + 1.0),
            "is_active": rng.gen_bool(0.5),
            "created_date": (base + Duration::days(rng.gen_range(0..=365))).to_rfc3339(),
            "tags": (0..ntags).map(|_| pick(rng, &tags)).collect::<Vec<_>>(),
        }));
    }
    let active = records.iter().filter(|r| r["is_active"] == json!(true)).count();
    let total: f64 = records.iter().filter_map(|r| r["value"].as_f64()).sum();
    let avg = if count == 0 { 0.0 } else { round2(records.iter().filter_map(|r| r["rating"].as_f64()).sum::<f64>() / count as f64) };
    let mut cats: Vec<&str> = records.iter().filter_map(|r| r["category"].as_str()).collect();
    cats.sort_unstable();
    cats.dedup();
    let mut comps: Vec<&str> = records.iter().filter_map(|r| r["company"].as_str()).collect();
    comps.sort_unstable();
    comps.dedup();
    json!({"records": records, "summary": {"total_count": count, "active_count": active, "total_value": total, "average_rating": avg, "categories": cats, "companies": comps}})
}

/// The customer table of the DataFrame output.
pub fn mock_table(rng: &mut StdRng, count: usize) -> Table {
    let first = ["John", "Jane", "Michael", "Sarah", "David", "Emily", "Robert", "Lisa", "William", "Jennifer"];
    let last = ["Smith", "Johnson", "Williams", "Brown", "Jones", "Garcia", "Miller", "Davis", "Rodriguez", "Martinez"];
    let cities = ["New York", "Los Angeles", "Chicago", "Houston", "Phoenix", "Philadelphia", "San Antonio", "San Diego", "Dallas", "San Jose"];
    let countries = ["USA", "Canada", "UK", "Germany", "France", "Australia", "Japan", "Brazil", "India", "Mexico"];
    let products = ["Product A", "Product B", "Product C", "Product D", "Product E", "Service X", "Service Y", "Service Z"];
    let base = Utc::now() - Duration::days(365);
    let mut rows = Vec::new();
    for i in 0..count {
        let (f, l) = (pick(rng, &first), pick(rng, &last));
        let age: i64 = rng.gen_range(18..=80);
        let order_value = round2(rng.gen_range(10..=1000) as f64 + rng.gen_range(0..100) as f64 / 100.0);
        let quantity: i64 = rng.gen_range(1..=10);
        let discount = round2(rng.gen_range(0..=30) as f64 / 100.0);
        let discounted = order_value * (1.0 - discount);
        let group = match age {
            ..=25 => "18-25",
            26..=35 => "26-35",
            36..=50 => "36-50",
            51..=65 => "51-65",
            _ => "65+",
        };
        let row: Map<String, Value> = [
            ("customer_id", json!(format!("CUST-{}", 10_000 + i))),
            ("first_name", json!(f)),
            ("last_name", json!(l)),
            ("email", json!(format!("user{}@example.com", i + 1))),
            ("age", json!(age)),
            ("city", json!(pick(rng, &cities))),
            ("country", json!(pick(rng, &countries))),
            ("product", json!(pick(rng, &products))),
            ("order_date", json!((base + Duration::days(rng.gen_range(0..=365))).format("%Y-%m-%d").to_string())),
            ("order_value", json!(order_value)),
            ("quantity", json!(quantity)),
            ("discount", json!(discount)),
            ("is_premium", json!(rng.gen_bool(0.5))),
            ("satisfaction_score", json!(rng.gen_range(1..=10))),
            ("last_contact", json!((base + Duration::days(rng.gen_range(0..=365))).format("%Y-%m-%d").to_string())),
            ("full_name", json!(format!("{f} {l}"))),
            ("discounted_value", json!(discounted)),
            ("total_value", json!(discounted * quantity as f64)),
            ("age_group", json!(group)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        rows.push(row);
    }
    Table::from_rows(rows)
}

/// `MockDataGenerator`: a 50-row customer table, a Lorem Ipsum message and one JSON record, from a
/// deterministic seeded generator (same vertex + run id = same data).
pub struct MockDataGenerator;

#[async_trait]
impl Component for MockDataGenerator {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("MockDataGenerator", "Mock Data", "data_source")
            .description("Generate mock data for testing and development.")
            .icon("database")
            .output(OutputDef::new("dataframe_output", "Result", &["DataFrame", "Table"]).method("generate_dataframe_output"))
            .output(OutputDef::new("message_output", "Result", &["Message"]).method("generate_message_output"))
            .output(OutputDef::new("data_output", "Result", DATA).method("generate_data_output"))
    }
    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let mut rng = StdRng::seed_from_u64(seed_for(ctx, output));
        Ok(match output {
            "message_output" => {
                let t = pick(&mut rng, LOREM);
                ctx.set_status(json!(format!("Generated Lorem Ipsum message ({} characters)", t.chars().count())));
                message_value(t)
            }
            "data_output" => match mock_records(&mut rng, 1) {
                Value::Object(m) => {
                    ctx.set_status(json!("Generated JSON data with 1 record(s)"));
                    FlowValue::Data(Data::from_map(m))
                }
                _ => FlowValue::Data(Data::default()),
            },
            _ => FlowValue::Table(mock_table(&mut rng, 50)),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Webhook
// ---------------------------------------------------------------------------------------------

/// `Webhook` input: the server injects the request body into `data` (tweak); `curl` and `endpoint` are
/// display fields the server fills (`BACKEND_URL` / `CURL_WEBHOOK` placeholders until then).
pub struct Webhook {
    opts: BuiltinOptions,
}

impl Webhook {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

/// Parse a webhook payload like Langflow: JSON (bare `"\n"` newlines inside strings tolerated), else
/// `{"payload": <raw>}` plus a status explaining the problem.
pub fn parse_webhook_payload(raw: &str) -> (Map<String, Value>, Option<String>) {
    let fixed = raw.replace("\"\n\"", "\"\\n\"");
    match serde_json::from_str::<Value>(if fixed.trim().is_empty() { "{}" } else { &fixed }) {
        Ok(Value::Object(m)) => (m, None),
        Ok(other) => ([("payload".to_owned(), other)].into_iter().collect(), None),
        Err(_) => ([("payload".to_owned(), json!(raw))].into_iter().collect(), Some(format!("Invalid JSON payload. Please check the format.\n\n{raw}"))),
    }
}

#[async_trait]
impl Component for Webhook {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("Webhook", "Webhook", "input_output")
            .icon("webhook")
            .input(InputSpec::multiline("data", "Payload").advanced().info("Receives a payload from external systems via HTTP POST."))
            .input(InputSpec::multiline("curl", "cURL").value(json!("CURL_WEBHOOK")).advanced().with_input_types(&[]))
            .input(InputSpec::multiline("endpoint", "Endpoint").value(json!("BACKEND_URL")).with_input_types(&[]).attr("copy_field", json!(true)))
            .output(OutputDef::new("output_data", "JSON", DATA).method("build_data"));
        t.documentation = "https://docs.langflow.org/component-webhook".into();
        t
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let raw = ctx.text("data")?;
        if raw.is_empty() {
            ctx.set_status(json!("No data provided."));
            return Ok(FlowValue::Data(Data::from_map(Map::new())));
        }
        let (body, problem) = parse_webhook_payload(&raw);
        ctx.set_status(problem.map(Value::String).unwrap_or_else(|| Value::Object(body.clone())));
        Ok(FlowValue::Data(Data::from_map(body)))
    }

    fn update_build_config(&self, node: &mut FrontendNode, field: &str, value: &Value) -> Result<(), ComponentError> {
        // `flow_id` refresh (host side): fill the display fields when the host knows its public URL
        if field == "endpoint" || field == "curl" {
            if let Some(url) = value.as_str().filter(|s| s.starts_with("http")) {
                if let Some(f) = node.field_mut("endpoint") {
                    f.value = Maybe::Value(json!(url));
                }
                if let Some(f) = node.field_mut("curl") {
                    f.value = Maybe::Value(json!(webhook_curl(url)));
                }
            }
        }
        let _ = &self.opts;
        Ok(())
    }
}

/// The cURL example shown on the node for a webhook URL.
pub fn webhook_curl(url: &str) -> String {
    format!("curl -X POST \\\n  \"{url}\" \\\n  -H 'Content-Type: application/json' \\\n  -d '{{\"any\": \"data\"}}'")
}

/// Fill a Webhook node's `endpoint` / `curl` display fields from the host [`crate::options::ServerInfo`]
/// (servers call this when they serve the flow to the editor).
pub async fn fill_webhook_fields(opts: &BuiltinOptions, node: &mut FrontendNode, flow_id: &str) {
    let Some(si) = &opts.server_info else { return };
    let url = si.webhook_url(flow_id).await;
    if let Some(f) = node.field_mut("endpoint") {
        f.value = Maybe::Value(json!(url));
    }
    if let Some(f) = node.field_mut("curl") {
        f.value = Maybe::Value(json!(webhook_curl(&url)));
    }
}

// ---------------------------------------------------------------------------------------------
// Triggers
// ---------------------------------------------------------------------------------------------

/// Template field the server writes the firing event into.
pub const TRIGGER_EVENT_FIELD: &str = "event_payload";

fn event_input() -> InputSpec {
    InputSpec::multiline(TRIGGER_EVENT_FIELD, "Event")
        .with_input_types(&[])
        .advanced()
        .info("Set by the server when this trigger fires: the JSON event the run was started with. Leave it empty; a manual run simply reports that no trigger event was present. Paste an event here to rehearse the downstream flow by hand.")
}

fn build_event(ctx: &ComponentContext, kind: &str) -> Result<FlowValue, ComponentError> {
    let raw = match ctx.input(TRIGGER_EVENT_FIELD) {
        Some(FlowValue::Json(Value::Object(o))) => return Ok(FlowValue::Data(Data::from_map(o.clone()))),
        Some(v) => v.to_text()?,
        None => String::new(),
    };
    if raw.trim().is_empty() {
        ctx.set_status(json!("No trigger event: this run was not started by a trigger."));
        return Ok(FlowValue::Data(Data::from_map(Map::new())));
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(o)) => {
            ctx.set_status(json!(format!("{} event {}", o.get("kind").and_then(Value::as_str).unwrap_or(kind), o.get("event_id").and_then(Value::as_str).unwrap_or(""))));
            Ok(FlowValue::Data(Data::from_map(o)))
        }
        Ok(_) => {
            ctx.set_status(json!("The trigger event could not be read: it is not a JSON object."));
            Ok(FlowValue::Data(Data::from_map(Map::new())))
        }
        Err(_) => {
            ctx.set_status(json!("The trigger event could not be read: it is not valid JSON."));
            Ok(FlowValue::Data(Data::from_map(Map::new())))
        }
    }
}

/// Validate the optional payload schema of an inbound webhook trigger (a JSON object or empty).
pub fn validate_payload_schema(raw: &str) -> Result<Option<Map<String, Value>>, ComponentError> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(o)) => Ok(Some(o)),
        Ok(_) => Err(ComponentError::build("The payload schema must be a JSON object.")),
        Err(_) => Err(ComponentError::build("The payload schema must be valid JSON, or empty to accept any body.")),
    }
}

/// `InboundWebhookTrigger`: runs the flow when a signed request reaches the trigger URL (server side,
/// spec 10 2.14); here it hands the firing event to the flow.
pub struct InboundWebhookTrigger;

impl InboundWebhookTrigger {
    /// The config the server stores on the trigger row.
    pub fn trigger_config(payload_schema: &str, share_session: bool) -> Result<Value, ComponentError> {
        let mut c = json!({"share_session": share_session});
        if let Some(s) = validate_payload_schema(payload_schema)? {
            c["payload_schema"] = Value::Object(s);
        }
        Ok(c)
    }
}

#[async_trait]
impl Component for InboundWebhookTrigger {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("InboundWebhookTrigger", "Inbound Webhook", "triggers")
            .description("Run this flow when a signed HTTP request arrives at this trigger's own URL.")
            .icon("Webhook")
            .input(event_input())
            .input(InputSpec::multiline("payload_schema", "Payload schema").value(json!("")).with_input_types(&[]).advanced().info("Optional JSON object describing the body you expect. Leave empty to accept any JSON body. It documents the contract for whoever calls this webhook; it does not replace the signature check."))
            .input(InputSpec::bool("share_session", "Share session across deliveries").value(json!(false)).advanced().info("Off: every delivery gets its own session. On: all deliveries share one session, so an agent downstream keeps memory between calls."))
            .output(OutputDef::new("trigger_event", "Event", DATA).method("build_event"));
        t.documentation = "https://docs.langflow.org/triggers".into();
        t
    }
    /// Like Langflow's `build_event`: the configuration is validated where the server stores it (flow
    /// save), so a manual run with an unfinished configuration still yields the (empty) event.
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        build_event(ctx, "inbound_webhook")
    }
}

/// Catch-up policies of `ScheduleTrigger`.
pub const CATCHUP_POLICIES: &[&str] = &["coalesce", "skip"];

/// Syntactic check of a five-field cron expression (normalised whitespace).
pub fn validate_cron_expression(expr: &str) -> Result<String, ComponentError> {
    if expr.trim().is_empty() {
        return Err(ComponentError::build("A cron expression is required, for example '0 8 * * 1-5'."));
    }
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(ComponentError::build(format!("A cron expression has 5 fields (minute hour day-of-month month day-of-week), got {}: {expr:?}", fields.len())));
    }
    let ranges = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)];
    for (f, (lo, hi)) in fields.iter().zip(ranges) {
        for part in f.split(',') {
            let (range, step) = part.split_once('/').map(|(r, s)| (r, Some(s))).unwrap_or((part, None));
            if let Some(s) = step {
                if !s.parse::<u32>().is_ok_and(|n| n > 0) {
                    return Err(ComponentError::build(format!("Invalid step '{s}' in cron field '{f}'")));
                }
            }
            if range == "*" {
                continue;
            }
            let ok_num = |x: &str| x.parse::<u32>().is_ok_and(|n| n >= lo && n <= hi) || (x.len() == 3 && x.chars().all(|c| c.is_ascii_alphabetic()));
            let ok = match range.split_once('-') {
                Some((a, b)) => ok_num(a) && ok_num(b),
                None => ok_num(range),
            };
            if !ok {
                return Err(ComponentError::build(format!("Invalid value '{range}' in cron field '{f}' (allowed {lo}-{hi})")));
            }
        }
    }
    Ok(fields.join(" "))
}

/// Check an IANA time zone name.
pub fn validate_timezone(name: &str) -> Result<String, ComponentError> {
    if name.trim().is_empty() {
        return Err(ComponentError::build("A timezone is required, for example 'Europe/Lisbon'."));
    }
    name.trim().parse::<chrono_tz::Tz>().map(|_| name.trim().to_owned()).map_err(|_| ComponentError::build(format!("Unknown timezone {name:?}; use an IANA name such as 'Europe/Lisbon'.")))
}

/// `ScheduleTrigger`: runs the flow on a cron schedule in a time zone (fired by the server, spec 10
/// 2.14); here it validates its configuration and hands the firing event to the flow.
pub struct ScheduleTrigger;

impl ScheduleTrigger {
    /// The config the server stores on the trigger row.
    pub fn trigger_config(cron: &str, timezone: &str, catchup: &str, share_session: bool) -> Result<Value, ComponentError> {
        Ok(json!({
            "cron": validate_cron_expression(cron)?,
            "timezone": validate_timezone(timezone)?,
            "catchup_policy": if catchup.is_empty() { "coalesce" } else { catchup },
            "share_session": share_session,
        }))
    }
}

#[async_trait]
impl Component for ScheduleTrigger {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("ScheduleTrigger", "Schedule", "triggers")
            .description("Run this flow on a cron schedule, evaluated in a timezone you choose.")
            .icon("Clock")
            .input(event_input())
            .input(InputSpec::message_text("cron_expression", "Cron expression").value(json!("0 8 * * 1-5")).with_input_types(&[]).required().info("Five fields: minute hour day-of-month month day-of-week. '0 8 * * 1-5' is every weekday at 08:00 in the timezone below."))
            .input(InputSpec::message_text("timezone", "Timezone").value(json!("UTC")).with_input_types(&[]).required().info("IANA timezone the expression is evaluated in, for example 'Europe/Lisbon'. Daylight-saving changes are applied, so 08:00 stays 08:00 local."))
            .input(InputSpec::dropdown("catchup_policy", "After downtime", CATCHUP_POLICIES).value(json!("coalesce")).advanced().info("What to do with ticks missed while the server was down. 'coalesce' runs once and reports the ticks that were missed; 'skip' waits for the next scheduled time."))
            .input(InputSpec::bool("share_session", "Share session across runs").value(json!(false)).advanced().info("Off: every run gets its own session. On: all runs share one session, so an agent downstream keeps memory between ticks."))
            .output(OutputDef::new("trigger_event", "Event", DATA).method("build_event"));
        t.documentation = "https://docs.langflow.org/triggers".into();
        t
    }
    /// Like Langflow's `build_event` (see [`InboundWebhookTrigger`]).
    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        build_event(ctx, "schedule")
    }
}

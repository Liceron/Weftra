//! `Agent` (built on nexura-agents) and `StructuredOutput`.

use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use nexura_agents::{Agent, Decisions, RunConfig, RunEventType, RunInterruption, Runner};
use nexura_core::{ChatModel, DynTool, GenerationRequest, Message};
use weftra_core::hitl::{PauseOption, PauseRequest, KIND_TOOL_APPROVAL};
use weftra_core::tools::APPROVAL_TAG_PREFIX;
use weftra_core::value::{Data, LfMessage, Table};
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use crate::options::BuiltinOptions;
use crate::processing::clean_json;
use crate::tools::{calculator_tool, current_date_tool};
use crate::util::*;

/// Default system prompt of the agent component.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are a helpful assistant that can use tools to answer questions and perform tasks.";

fn model_inputs() -> Vec<InputSpec> {
    let labels: Vec<&str> = crate::models::Provider::available().into_iter().map(crate::models::Provider::label).collect();
    let mut model = InputSpec::new("model", "Language Model", InputKind::Model { model_type: "language".into() }).required().real_time_refresh().with_input_types(&["LanguageModel"]).info("Select your model provider");
    model.value = Some(json!([{"name": "gpt-4o-mini", "icon": "OpenAI", "provider": "OpenAI", "metadata": {}}]));
    vec![
        model,
        InputSpec::str("model_name", "Model Name Override").advanced(),
        InputSpec::dropdown("provider", "Provider Override", &labels).value(json!("")).advanced(),
        InputSpec::secret("api_key", "API Key").real_time_refresh().info("Model Provider API key"),
        InputSpec::str("base_url", "Base URL").advanced(),
    ]
}

/// The `Agent` component.
pub struct AgentComponent {
    opts: BuiltinOptions,
}

impl AgentComponent {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }

    async fn history(&self, ctx: &ComponentContext, input: &LfMessage) -> Result<Vec<Message>, ComponentError> {
        let n = int_or(ctx, "n_messages", 100)?.max(0) as usize;
        if n == 0 {
            return Ok(vec![]);
        }
        let mem = match ctx.input("memory") {
            Some(FlowValue::Memory(m)) => m.clone(),
            _ => self.opts.memory.clone(),
        };
        let session = input.session_id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| ctx.session_id.clone());
        let mut msgs = mem.messages(&session, None).await?;
        // the chat input stores the current message before the agent runs: do not send it twice
        if let Some(i) = msgs.iter().rposition(|m| (input.id.is_some() && m.id == input.id) || (m.text == input.text && m.sender == input.sender)) {
            msgs.remove(i);
        }
        if msgs.len() > n {
            msgs = msgs.split_off(msgs.len() - n);
        }
        Ok(msgs.iter().filter(|m| !m.text.is_empty()).map(LfMessage::to_chat_message).collect())
    }

    /// `structured_response` with an output schema: one schema-constrained model call (Langflow's
    /// structured-output path), system = instructions + format instructions, user = the input.
    /// `None` without a schema (the agent's answer is parsed as JSON instead).
    async fn structured(&self, ctx: &ComponentContext) -> Result<Option<Data>, ComponentError> {
        let rows = schema_rows(ctx)?;
        if rows.is_empty() {
            return Ok(None);
        }
        let schema = schema_from_rows(&rows)?;
        let model = language_model(ctx, &self.opts)?;
        let input = ctx.input("input_value").map(FlowValue::to_text).transpose()?.unwrap_or_default();
        let mut system = text_or(ctx, "system_prompt", DEFAULT_SYSTEM_PROMPT)?;
        if let Some(f) = opt(ctx, "format_instructions")? {
            system.push_str("\n\n");
            system.push_str(&f);
        }
        let req = GenerationRequest::new(vec![Message::system(system), Message::user(input)]).with_schema("structured_output", schema);
        let resp = model.generate(req, &exec_ctx(ctx)).await.map_err(nx)?;
        let cleaned = clean_json(resp.message.text(), false, false, true).map_err(|e| ComponentError::build(format!("the model did not return valid JSON: {e}")))?;
        let v: Value = serde_json::from_str(&cleaned).map_err(err)?;
        Ok(Some(match v {
            Value::Object(o) => Data::from_map(o),
            other => Data::from_map([("results".to_owned(), other)].into_iter().collect()),
        }))
    }

    async fn run_agent(&self, ctx: &ComponentContext) -> Result<LfMessage, ComponentError> {
        let model = language_model(ctx, &self.opts)?;
        // Langflow passes an empty input through (the system prompt may carry the whole task)
        let input = match ctx.input("input_value") {
            Some(v) => v.to_message()?,
            None => LfMessage::new(""),
        };
        let mut tools: Vec<DynTool> = match ctx.input("tools") {
            Some(FlowValue::Tools(t)) => t.clone(),
            _ => vec![],
        };
        if bool_or(ctx, "add_calculator_tool", false)? {
            tools.push(calculator_tool());
        }
        if bool_or(ctx, "add_current_date_tool", false)? {
            tools.push(current_date_tool());
        }
        let gated = tools.iter().any(|t| t.requires_approval());
        let instructions = text_or(ctx, "system_prompt", DEFAULT_SYSTEM_PROMPT)?;
        let max_iter = int_or(ctx, "max_iterations", 15)?.max(1) as u32;
        let agent = Agent::builder("Agent").instructions(instructions).model(model).tools(tools.clone()).max_turns(max_iter).build().map_err(nx)?;
        let history = self.history(ctx, &input).await?;
        let stream = bool_or(ctx, "stream", true)? && !gated;
        let cfg = RunConfig { history: Some(history), exec: exec_ctx(ctx), stream_text: stream, ..RunConfig::default() };
        let runner = Runner::new();
        let prompt = input.text.clone();
        if gated {
            return run_with_approval(ctx, &runner, &agent, &tools, prompt, cfg).await;
        }
        if !stream {
            let r = runner.run_with(&agent, prompt, cfg).await.map_err(nx)?;
            let mut m = ai_message(r.final_output);
            m.properties.insert("usage".into(), serde_json::to_value(&r.usage).unwrap_or(Value::Null));
            m.properties.insert("tool_calls".into(), json!(r.tool_calls_count));
            return Ok(m);
        }
        let events = runner.run_streamed_with(&agent, prompt, cfg);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let driver = async move {
            let mut events = events;
            let mut final_text: Option<String> = None;
            let mut error = None;
            while let Some(ev) = events.next().await {
                match ev {
                    Ok(e) => match e.kind {
                        RunEventType::TextDelta => {
                            if let Some(t) = e.data.get("text").and_then(Value::as_str) {
                                let _ = tx.send(t.to_owned());
                            }
                        }
                        RunEventType::RunCompleted => final_text = e.data.get("output").and_then(Value::as_str).map(str::to_owned),
                        _ => {}
                    },
                    Err(e) => {
                        error = Some(e);
                        break;
                    }
                }
            }
            (final_text, error)
        };
        let chunks = Box::pin(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|v| (v, rx)) }));
        let (streamed, (final_text, error)) = futures::join!(ctx.stream_message(ai_message(""), chunks), driver);
        let mut m = streamed?;
        if let Some(e) = error {
            return Err(nx(e));
        }
        if let Some(t) = final_text {
            m.text = t;
        }
        Ok(m)
    }
}

fn decision_label(d: &str) -> String {
    match d {
        "approve" => "Approve".into(),
        "edit" => "Edit".into(),
        "reject" => "Reject".into(),
        "respond" => "Respond".into(),
        other => {
            let mut c = other.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
    }
}

/// The tool-approval pause request of an agent interruption (Langflow `ToolApprovalMixin`).
fn approval_request(ctx: &ComponentContext, interruption: &RunInterruption, tools: &[DynTool]) -> PauseRequest {
    let names: Vec<String> = interruption.pending.iter().map(|c| c.name.clone()).collect();
    let mut allowed: Vec<String> = Vec::new();
    for t in tools.iter().filter(|t| names.contains(&t.name())) {
        for tag in t.tags() {
            if let Some(a) = tag.strip_prefix(APPROVAL_TAG_PREFIX) {
                if !allowed.iter().any(|x| x == a) {
                    allowed.push(a.to_owned());
                }
            }
        }
    }
    if allowed.is_empty() {
        allowed = vec!["approve".into(), "reject".into()];
    }
    let options = allowed.iter().map(|a| PauseOption::new(a.clone(), decision_label(a))).collect();
    let mut req = PauseRequest::new(ctx.interrupt_request_id(&interruption.interruption_id), KIND_TOOL_APPROVAL, format!("Approve tool call: {}", names.join(", ")), options);
    req.allowed_decisions = allowed;
    req
}

/// Map the human decision (`{action_id, values}`) to the runner's decisions for every pending call.
fn runner_decisions(interruption: &RunInterruption, decision: &Value) -> Result<Decisions, ComponentError> {
    let action = decision.get("action_id").and_then(Value::as_str).unwrap_or("approve");
    let values = decision.get("values").cloned().unwrap_or(Value::Null);
    let message = values.get("message").or_else(|| values.get("response")).and_then(Value::as_str).unwrap_or("").to_owned();
    let mut d = Decisions::new();
    for call in &interruption.pending {
        d = match action {
            "approve" => d.approve(call.id.clone(), interruption.decision_digest(call).map_err(nx)?),
            "edit" => d.approve_with(call.id.clone(), values.get("args").cloned().unwrap_or_else(|| values.clone()), None),
            "respond" => d.reject(call.id.clone(), message.clone()),
            _ => d.reject(call.id.clone(), if message.is_empty() { "Rejected by the reviewer.".to_owned() } else { message.clone() }),
        };
    }
    Ok(d)
}

/// Run (or resume) an agent whose tools need approval. The runner's interruption is kept in the
/// graph context (and therefore in the engine checkpoint) while the run waits for the human.
async fn run_with_approval(ctx: &ComponentContext, runner: &Runner, agent: &Agent, tools: &[DynTool], prompt: String, cfg: RunConfig) -> Result<LfMessage, ComponentError> {
    let key = format!("{}:agent_interruption", ctx.vertex_id);
    let pending = match ctx.ctx_get(&key) {
        Some(Value::String(js)) => Some(RunInterruption::from_json(&js).map_err(nx)?),
        _ => None,
    };
    let result = match pending {
        Some(interruption) => {
            let rid = ctx.interrupt_request_id(&interruption.interruption_id);
            let Some(decision) = ctx.decision_for(&rid) else {
                return Err(match ctx.pause(approval_request(ctx, &interruption, tools)) {
                    Err(e) => e,
                    Ok(never) => match never {},
                });
            };
            let decisions = runner_decisions(&interruption, &decision)?;
            ctx.ctx_set(&key, Value::Null);
            runner.resume_with(agent, &interruption, decisions, cfg).await.map_err(nx)?
        }
        None => runner.run_with(agent, prompt, cfg).await.map_err(nx)?,
    };
    if let Some(interruption) = result.interruption {
        let req = approval_request(ctx, &interruption, tools);
        ctx.ctx_set(&key, Value::String(interruption.to_json().map_err(nx)?));
        ctx.set_status(json!("Awaiting human approval"));
        return Err(match ctx.pause(req) {
            Err(e) => e,
            Ok(never) => match never {},
        });
    }
    let mut m = ai_message(result.final_output);
    m.properties.insert("usage".into(), serde_json::to_value(&result.usage).unwrap_or(Value::Null));
    m.properties.insert("tool_calls".into(), json!(result.tool_calls_count));
    Ok(m)
}

#[async_trait]
impl Component for AgentComponent {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("Agent", "Agent", "models_and_agents").description("Define the agent's instructions, then enter a task to complete using tools.").icon("bot");
        t.documentation = "https://docs.langflow.org/agents".into();
        t = t.input(InputSpec::message("input_value", "Input").tool_mode().info("The input provided by the user for the agent to process."));
        for i in model_inputs() {
            t = t.input(i);
        }
        // IBM watsonx.ai settings (hidden until the model input selects watsonx)
        #[cfg(feature = "ext-a")]
        for i in crate::ext_a::llm_ops::watsonx_inputs() {
            t = t.input(i);
        }
        t = t
            .input(InputSpec::new("system_prompt", "Agent Instructions", InputKind::Multiline).value(json!(DEFAULT_SYSTEM_PROMPT)).info("System Prompt: Initial instructions and context provided to guide the agent's behavior."))
            .input(InputSpec::handle("tools", "Tools", &["Tool"]).list().info("These are the tools that the agent can use to help with tasks."))
            .input(InputSpec::handle("memory", "External Memory", &["Memory"]).advanced().info("Retrieve messages from an external memory. If empty, it will use the built-in memory."))
            .input(InputSpec::message_text("context_id", "Context ID").value(json!("")).advanced())
            .input(InputSpec::int("n_messages", "Number of Chat History Messages").value(json!(100)).advanced().info("Number of chat history messages to retrieve."))
            .input(InputSpec::int("max_tokens", "Max Tokens").advanced())
            .input(InputSpec::slider("temperature", "Temperature", 0.0, 1.0, 0.01).value(json!(0.1)).advanced())
            .input(InputSpec::multiline("format_instructions", "Output Format Instructions").value(json!("You are an AI that extracts structured JSON objects from unstructured text.")).advanced())
            .input(InputSpec::table("output_schema", "Output Schema").advanced().info("Schema Validation: Define the structure and data types for structured output."))
            .input(InputSpec::bool("stream", "Stream").value(json!(true)).info("Stream the response from the model. Streaming works only in Chat."))
            .input(InputSpec::bool("add_current_date_tool", "Current Date").value(json!(true)).advanced().info("If true, will add a tool to the agent that returns the current date."))
            .input(InputSpec::bool("add_calculator_tool", "Calculator").value(json!(false)).advanced().info("If true, will add a calculator tool to the agent."))
            .input(InputSpec::bool("handle_parsing_errors", "Handle Parse Errors").value(json!(true)).advanced())
            .input(InputSpec::int("max_iterations", "Max Iterations").value(json!(15)).advanced().info("The maximum number of attempts the agent can make to complete its task before it stops."));
        t.output(OutputDef::new("response", "Response", &["Message"]).method("message_response")).output(OutputDef::new("structured_response", "Structured Response", &["Data", "JSON"]).method("json_response").no_tool())
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        // both outputs share one run per build
        let key = format!("{}_agent_message", ctx.vertex_id);
        if output == "structured_response" && ctx.once("agent_structured") {
            if let Some(d) = self.structured(ctx).await? {
                return Ok(FlowValue::Data(d));
            }
        }
        if ctx.once("agent_run") {
            let m = self.run_agent(ctx).await?;
            ctx.ctx_set(&key, m.to_json());
        }
        let m: LfMessage = ctx.ctx_get(&key).and_then(|v| serde_json::from_value(v).ok()).ok_or_else(|| ComponentError::build("the agent produced no response"))?;
        if output == "structured_response" {
            let cleaned = clean_json(&m.text, false, false, true)?;
            let v: Value = serde_json::from_str(&cleaned).map_err(err)?;
            return Ok(FlowValue::Data(match v {
                Value::Object(o) => Data::from_map(o),
                other => Data::from_map([("results".to_owned(), other)].into_iter().collect()),
            }));
        }
        ctx.set_status(json!(m.text));
        Ok(FlowValue::Message(m))
    }
}

/// The rows of the `output_schema` table input (a table, a list of one-row tables from a stored literal,
/// or a JSON array).
fn schema_rows(ctx: &ComponentContext) -> Result<Vec<Map<String, Value>>, ComponentError> {
    Ok(match ctx.input("output_schema") {
        Some(FlowValue::Json(Value::Array(a))) => a.iter().filter_map(|x| x.as_object().cloned()).collect(),
        Some(v) => v.to_table()?.rows,
        None => vec![],
    })
}

/// Build a JSON schema from `StructuredOutput` table rows (`name`, `description`, `type`, `multiple`).
pub fn schema_from_rows(rows: &[Map<String, Value>]) -> Result<Value, ComponentError> {
    let mut props = Map::new();
    let mut required = Vec::new();
    for r in rows {
        let name = r.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| ComponentError::build("every output schema row needs a name"))?;
        let ty = match r.get("type").and_then(Value::as_str).unwrap_or("str") {
            "int" | "integer" => "integer",
            "float" | "number" => "number",
            "bool" | "boolean" => "boolean",
            "dict" | "object" => "object",
            _ => "string",
        };
        let multiple = match r.get("multiple") {
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
            _ => false,
        };
        let mut p = if multiple { json!({"type": "array", "items": {"type": ty}}) } else { json!({"type": ty}) };
        if let Some(d) = r.get("description").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            p["description"] = json!(d);
        }
        props.insert(name.to_owned(), p);
        required.push(json!(name));
    }
    if props.is_empty() {
        return Err(ComponentError::build("the output schema is empty"));
    }
    Ok(json!({"type": "object", "properties": props, "required": required, "additionalProperties": false}))
}

/// `StructuredOutput`: model plus schema gives structured data.
pub struct StructuredOutput {
    opts: BuiltinOptions,
}

impl StructuredOutput {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

fn default_schema_rows() -> Value {
    json!([{"name": "field", "description": "description of field", "type": "str", "multiple": "False"}])
}

#[async_trait]
impl Component for StructuredOutput {
    fn template(&self) -> ComponentTemplate {
        let mut t = ComponentTemplate::new("StructuredOutput", "Structured Output", "llm_operations").description("Uses an LLM to generate structured data. Ideal for extraction and consistency.").icon("braces");
        for i in model_inputs() {
            t = t.input(i);
        }
        let mut schema = InputSpec::table("output_schema", "Output Schema").required().info("Define the structure and data types for the model's output.");
        schema.value = Some(default_schema_rows());
        t.input(InputSpec::multiline("input_value", "Input Message").tool_mode().info("The input message to the language model."))
            .input(InputSpec::multiline("system_prompt", "Format Instructions").value(json!("You are an AI that extracts structured JSON objects from unstructured text. Use a predefined schema with expected types (str, int, float, bool, dict). Extract ALL relevant instances that match the schema.")).required().advanced())
            .input(InputSpec::message_text("schema_name", "Schema Name").advanced().info("Provide a name for the output data schema."))
            .input(schema)
            .output(OutputDef::new("structured_output", "Structured Output", &["Data", "JSON"]).method("build_structured_output"))
            .output(OutputDef::new("dataframe_output", "Structured Output", &["DataFrame", "Table"]).method("build_structured_dataframe"))
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let rows = schema_rows(ctx)?;
        let schema = schema_from_rows(&rows)?;
        let model: Arc<dyn ChatModel> = language_model(ctx, &self.opts)?;
        let input = ctx.text("input_value")?;
        if input.trim().is_empty() {
            return Err(ComponentError::build("Input message cannot be empty"));
        }
        let mut messages = Vec::new();
        if let Some(s) = opt(ctx, "system_prompt")? {
            messages.push(Message::system(s));
        }
        messages.push(Message::user(input));
        let name = opt(ctx, "schema_name")?.unwrap_or_else(|| "structured_output".to_owned());
        let req = GenerationRequest::new(messages).with_schema(name, schema);
        let resp = model.generate(req, &exec_ctx(ctx)).await.map_err(nx)?;
        let text = resp.message.text().to_owned();
        let cleaned = clean_json(&text, false, false, true).map_err(|e| ComponentError::build(format!("the model did not return valid JSON: {e}")))?;
        let v: Value = serde_json::from_str(&cleaned).map_err(err)?;
        let items: Vec<Map<String, Value>> = match v {
            Value::Object(o) => match o.get("objects").or_else(|| o.get("results")) {
                Some(Value::Array(a)) if o.len() == 1 => a.iter().filter_map(|x| x.as_object().cloned()).collect(),
                _ => vec![o],
            },
            Value::Array(a) => a.into_iter().filter_map(|x| x.as_object().cloned()).collect(),
            _ => return Err(ComponentError::build("the model did not return a JSON object")),
        };
        if output == "dataframe_output" {
            return Ok(FlowValue::Table(Table::from_rows(items)));
        }
        Ok(FlowValue::Data(if items.len() == 1 {
            Data::from_map(items.into_iter().next().unwrap_or_default())
        } else {
            Data::from_map([("results".to_owned(), Value::Array(items.into_iter().map(Value::Object).collect()))].into_iter().collect())
        }))
    }
}

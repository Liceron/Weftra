//! End-to-end flows on the real `FlowEngine` with the built-in registry. No network: models are
#![cfg(all(feature = "openai", feature = "anthropic", feature = "qdrant", feature = "chroma"))]
//! `FakeChatModel` / `FakeEmbeddings` or provider clients over `MockTransport`.

use std::sync::Arc;

use indexmap::IndexMap;
use nexura_core::http::{Method, MockResponse, MockTransport};
use nexura_core::{ChatModel, ToolCall};
use weftra_components::{builtin_registry, BuiltinOptions, StaticFlowLoader};
use weftra_core::component::MapVariables;
use weftra_core::handle::{HandleStyle, EDGE_PREFIX_REACTFLOW};
use weftra_core::registry::set_tool_mode;
use weftra_core::wire::*;
use weftra_core::{ComponentContext, ComponentRegistry, FlowDoc, FlowEngine, FlowValue, RunRequest, RunResponse};
use nexura_llm::fake::{FakeChatModel, Response};
use nexura_llm::ProviderOptions;
use serde_json::{json, Map, Value};

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

struct Fb {
    reg: Arc<ComponentRegistry>,
    nodes: Vec<NodeDoc>,
    edges: Vec<EdgeDoc>,
}

impl Fb {
    fn new(reg: &Arc<ComponentRegistry>) -> Self {
        Self { reg: reg.clone(), nodes: vec![], edges: vec![] }
    }
    fn node(mut self, id: &str, ty: &str) -> Self {
        let fe = self.reg.frontend_node(ty).unwrap_or_else(|| panic!("component {ty} is not registered"));
        self.nodes.push(NodeDoc {
            id: id.into(),
            node_type: "genericNode".to_owned().into(),
            position: Maybe::Absent,
            data: NodeData { id: id.to_owned().into(), component: ty.to_owned().into(), node: Maybe::Value(fe), ..NodeData::default() },
            extra: Map::new(),
        });
        self
    }
    fn nd(&mut self, id: &str) -> &mut NodeDoc {
        self.nodes.iter_mut().find(|n| n.id == id).unwrap()
    }
    fn val(mut self, id: &str, field: &str, v: Value) -> Self {
        self.nd(id).data.frontend_mut().field_mut(field).unwrap_or_else(|| panic!("no field {field} on {id}")).value = Maybe::Value(v);
        self
    }
    /// Run the component's `update_build_config` so dynamic fields (prompt variables) appear.
    fn template(mut self, id: &str, text: &str) -> Self {
        let ty = self.nd(id).component_type();
        let comp = self.reg.get(&ty).unwrap();
        let node = self.nd(id).data.frontend_mut();
        comp.update_build_config(node, "template", &json!(text)).unwrap();
        node.field_mut("template").unwrap().value = Maybe::Value(json!(text));
        self
    }
    fn tool_mode(mut self, id: &str) -> Self {
        let ty = self.nd(id).component_type();
        let tpl = self.reg.template(&ty).unwrap().clone();
        set_tool_mode(self.nd(id).data.frontend_mut(), &tpl, true);
        self
    }
    fn source_handle(&mut self, s: &str, out: &str) -> SourceHandle {
        let n = self.nd(s);
        let o = n.data.frontend().outputs().iter().find(|o| o.name_str() == out).unwrap_or_else(|| panic!("no output {out} on {s}")).clone();
        let types: Vec<&str> = o.types_slice().iter().map(String::as_str).collect();
        SourceHandle::new(&n.component_type(), s, out, &types)
    }
    fn push_edge(mut self, s: &str, t: &str, sh: SourceHandle, th: TargetHandle) -> Self {
        let mut e = EdgeDoc {
            id: Maybe::Absent,
            source: s.into(),
            target: t.into(),
            source_handle: Maybe::Absent,
            target_handle: Maybe::Absent,
            data: Maybe::Value(EdgeData { source_handle: sh.into(), target_handle: th.into(), extra: Map::new() }),
            extra: Map::new(),
        };
        e.canonicalize(EDGE_PREFIX_REACTFLOW, HandleStyle::Compact).unwrap();
        self.edges.push(e);
        self
    }
    fn edge(mut self, s: &str, out: &str, t: &str, field: &str) -> Self {
        let sh = self.source_handle(s, out);
        let f = self.nd(t).data.frontend().field(field).unwrap_or_else(|| panic!("no field {field} on {t}")).clone();
        let its: Vec<&str> = f.input_types_slice().iter().map(String::as_str).collect();
        let th = TargetHandle::field(field, t, &its, f.type_name());
        self.push_edge(s, t, sh, th)
    }
    fn loop_edge(mut self, s: &str, out: &str, loop_id: &str, loop_out: &str) -> Self {
        let sh = self.source_handle(s, out);
        let lo = self.nd(loop_id).data.frontend().outputs().iter().find(|o| o.name_str() == loop_out).unwrap().clone();
        let th = TargetHandle {
            data_type: self.nd(loop_id).component_type().into(),
            id: loop_id.to_owned().into(),
            name: loop_out.to_owned().into(),
            output_types: lo.loop_types.clone(),
            ..TargetHandle::default()
        };
        self.push_edge(s, loop_id, sh, th)
    }
    fn data(self) -> FlowData {
        FlowData { nodes: self.nodes, edges: self.edges, viewport: Maybe::Absent, extra: Map::new() }
    }
}

fn fake_opts(model: Arc<FakeChatModel>) -> BuiltinOptions {
    let opts = BuiltinOptions::default();
    let m = model.clone();
    opts.models.register("fake", Arc::new(move |_name, _o| Ok(m.clone() as Arc<dyn ChatModel>)));
    opts
}

fn setup(opts: &BuiltinOptions) -> (Arc<ComponentRegistry>, Arc<FlowEngine>) {
    let reg = Arc::new(builtin_registry(opts.clone()));
    let engine = Arc::new(FlowEngine::new(reg.clone()));
    opts.engine.bind(&engine);
    (reg, engine)
}

fn out_text(resp: &RunResponse, id: &str) -> String {
    let rd = resp.outputs[0].outputs.iter().find(|r| r.component_id == id).unwrap_or_else(|| panic!("no result for {id}: {:?}", resp.outputs[0].outputs.iter().map(|r| &r.component_id).collect::<Vec<_>>()));
    rd.messages.first().unwrap_or_else(|| panic!("{id} produced no message: {:?}", rd.results)).message.clone()
}

fn last_user_text(r: &nexura_core::GenerationRequest) -> String {
    r.messages.iter().rev().find(|m| m.role == nexura_core::Role::User).map(|m| m.text().to_owned()).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Flows
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn basic_prompting_chat_input_prompt_model_chat_output() {
    let fake = Arc::new(FakeChatModel::from_fn(|r| Response::text(format!("echo: {}", last_user_text(r)))));
    let opts = fake_opts(fake.clone());
    let (reg, engine) = setup(&opts);
    let data = Fb::new(&reg)
        .node("ChatInput-1", "ChatInput")
        .node("Prompt-1", "Prompt Template")
        .node("LanguageModelComponent-1", "LanguageModelComponent")
        .node("ChatOutput-1", "ChatOutput")
        .template("Prompt-1", "Answer briefly: {question}")
        .val("LanguageModelComponent-1", "provider", json!("Fake"))
        .val("LanguageModelComponent-1", "system_message", json!("Be terse."))
        .val("LanguageModelComponent-1", "temperature", json!(0.3))
        .edge("ChatInput-1", "message", "Prompt-1", "question")
        .edge("Prompt-1", "prompt", "LanguageModelComponent-1", "input_value")
        .edge("LanguageModelComponent-1", "text_output", "ChatOutput-1", "input_value")
        .data();
    let resp = engine.run(&data, RunRequest { flow_id: Some("f1".into()), session_id: Some("s1".into()), ..RunRequest::with_input("What is Rust?") }).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-1"), "echo: Answer briefly: What is Rust?");
    let req = fake.last_request().unwrap();
    assert_eq!(req.messages[0].text(), "Be terse.");
    assert_eq!(req.temperature, Some(0.3));
    // messages were stored in the chat memory under the session
    let stored = opts.memory.messages("s1", None).await.unwrap();
    assert_eq!(stored.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["What is Rust?", "echo: Answer briefly: What is Rust?"]);
    assert_eq!(stored[0].sender.as_deref(), Some("User"));
    assert_eq!(stored[1].sender.as_deref(), Some("Machine"));
}

#[tokio::test]
async fn streaming_model_emits_tokens_and_chat_output_keeps_the_message_id() {
    let fake = Arc::new(FakeChatModel::always("streamed reply").with_chunk_size(4));
    let opts = fake_opts(fake);
    let (reg, engine) = setup(&opts);
    let data = Fb::new(&reg)
        .node("ChatInput-1", "ChatInput")
        .node("LanguageModelComponent-1", "LanguageModelComponent")
        .node("ChatOutput-1", "ChatOutput")
        .val("LanguageModelComponent-1", "provider", json!("Fake"))
        .val("LanguageModelComponent-1", "stream", json!(true))
        .edge("ChatInput-1", "message", "LanguageModelComponent-1", "input_value")
        .edge("LanguageModelComponent-1", "text_output", "ChatOutput-1", "input_value")
        .data();
    let (sink, mut rx) = weftra_core::events::ChannelSink::new();
    let resp = engine.run(&data, RunRequest { events: Arc::new(sink), ..RunRequest::with_input("hi") }).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-1"), "streamed reply");
    let mut tokens = String::new();
    let mut ids = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let weftra_core::BuildEvent::Token { chunk, .. } = &ev {
            tokens.push_str(chunk);
        }
        if let weftra_core::BuildEvent::AddMessage(m) = &ev {
            if m["sender"] == "Machine" {
                ids.push(m["id"].clone());
            }
        }
    }
    assert_eq!(tokens, "streamed reply");
    ids.dedup();
    assert_eq!(ids.len(), 1, "model and ChatOutput must announce the same message id");
    assert_eq!(opts.memory.messages(&resp.session_id, None).await.unwrap().len(), 2);
}

#[tokio::test]
async fn chat_input_wired_to_chat_output_stores_a_separate_reply() {
    let opts = BuiltinOptions::default();
    let (reg, engine) = setup(&opts);
    let data = Fb::new(&reg).node("ChatInput-1", "ChatInput").node("ChatOutput-1", "ChatOutput").edge("ChatInput-1", "message", "ChatOutput-1", "input_value").data();
    let (sink, mut rx) = weftra_core::events::ChannelSink::new();
    let resp = engine.run(&data, RunRequest { events: Arc::new(sink), session_id: Some("s-echo".into()), ..RunRequest::with_input("hello there") }).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-1"), "hello there");
    let mut added = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let weftra_core::BuildEvent::AddMessage(m) = ev {
            added.push(m);
        }
    }
    assert_eq!(added.len(), 2, "{added:?}");
    assert_ne!(added[0]["id"], added[1]["id"], "the reply must not reuse the user's message id");
    assert_eq!((added[0]["sender"].as_str(), added[0]["sender_name"].as_str()), (Some("User"), Some("User")));
    assert_eq!((added[1]["sender"].as_str(), added[1]["sender_name"].as_str()), (Some("Machine"), Some("AI")));
    assert_eq!(added[1]["properties"]["source"]["id"], "ChatOutput-1");
    assert!(added.iter().all(|m| m["text"] == "hello there" && m["session_id"] == "s-echo"));
    let stored = opts.memory.messages("s-echo", None).await.unwrap();
    assert_eq!(stored.len(), 2);
    assert_ne!(stored[0].id, stored[1].id);
    assert_eq!(stored.iter().map(|m| (m.sender.as_deref(), m.text.as_str())).collect::<Vec<_>>(), [(Some("User"), "hello there"), (Some("Machine"), "hello there")]);
}

#[tokio::test]
async fn rag_file_split_ingest_then_search_parse_prompt_model_output() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("facts.txt");
    std::fs::write(&file, "Rust is a systems programming language.\nPython is a dynamic language.\nThe capital of France is Paris.").unwrap();
    let fake = Arc::new(FakeChatModel::from_fn(|r| Response::text(format!("ANSWER[{}]", last_user_text(r)))));
    let opts = fake_opts(fake.clone());
    let (reg, engine) = setup(&opts);
    let data = Fb::new(&reg)
        .node("File-1", "File")
        .node("SplitText-1", "SplitText")
        .node("EmbeddingModel-1", "EmbeddingModel")
        .node("LocalDB-1", "LocalDB")
        .node("ChatInput-1", "ChatInput")
        .node("ParseData-1", "ParseData")
        .node("Prompt-1", "Prompt Template")
        .node("LanguageModelComponent-1", "LanguageModelComponent")
        .node("ChatOutput-1", "ChatOutput")
        .val("File-1", "path", json!(file.to_string_lossy()))
        .val("SplitText-1", "separator", json!("\n"))
        .val("SplitText-1", "chunk_size", json!(40))
        .val("SplitText-1", "chunk_overlap", json!(0))
        .val("EmbeddingModel-1", "provider", json!("Fake"))
        .val("EmbeddingModel-1", "dimensions", json!(64))
        .val("LocalDB-1", "collection_name", json!("facts"))
        .val("LocalDB-1", "number_of_results", json!(1))
        .template("Prompt-1", "Context: {context}\nQuestion: {question}")
        .val("LanguageModelComponent-1", "provider", json!("Fake"))
        .edge("File-1", "dataframe", "SplitText-1", "data_inputs")
        .edge("SplitText-1", "dataframe", "LocalDB-1", "ingest_data")
        .edge("EmbeddingModel-1", "embeddings", "LocalDB-1", "embedding")
        .edge("ChatInput-1", "message", "LocalDB-1", "search_query")
        .edge("LocalDB-1", "search_results", "ParseData-1", "data")
        .edge("ParseData-1", "text", "Prompt-1", "context")
        .edge("ChatInput-1", "message", "Prompt-1", "question")
        .edge("Prompt-1", "prompt", "LanguageModelComponent-1", "input_value")
        .edge("LanguageModelComponent-1", "text_output", "ChatOutput-1", "input_value")
        .data();
    let resp = engine.run(&data, RunRequest::with_input("capital of France")).await.unwrap();
    let answer = out_text(&resp, "ChatOutput-1");
    assert!(answer.contains("Context: The capital of France is Paris."), "{answer}");
    assert!(answer.contains("Question: capital of France"), "{answer}");
    assert!(!answer.contains("Python"), "only the top-1 chunk is retrieved: {answer}");
    // the shared local store keeps the collection for later runs
    assert_eq!(opts.vector_store.collection_names(), ["facts"]);
    // running again re-ingests deterministically (no duplicates)
    engine.run(&data, RunRequest::with_input("capital of France")).await.unwrap();
    use nexura_core::VectorStore;
    assert_eq!(opts.vector_store.count("facts", None).await.unwrap(), 3);
}

#[tokio::test]
async fn router_branches_on_text_comparison() {
    let opts = BuiltinOptions::default();
    let (reg, engine) = setup(&opts);
    let build = |text: &str| {
        Fb::new(&reg)
            .node("ChatInput-1", "ChatInput")
            .node("ConditionalRouter-1", "ConditionalRouter")
            .node("ChatOutput-T", "ChatOutput")
            .node("ChatOutput-F", "ChatOutput")
            .val("ConditionalRouter-1", "operator", json!("contains"))
            .val("ConditionalRouter-1", "match_text", json!("yes"))
            .val("ConditionalRouter-1", "case_sensitive", json!(false))
            .val("ChatInput-1", "input_value", json!(text))
            .edge("ChatInput-1", "message", "ConditionalRouter-1", "input_text")
            .edge("ConditionalRouter-1", "true_result", "ChatOutput-T", "input_value")
            .edge("ConditionalRouter-1", "false_result", "ChatOutput-F", "input_value")
            .data()
    };
    let resp = engine.run(&build("YES, please"), RunRequest { input_type: "any".into(), output_type: "any".into(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-T"), "YES, please");
    assert!(!resp.outputs[0].outputs.iter().any(|r| r.component_id == "ChatOutput-F" && !r.messages.is_empty()));
    let resp = engine.run(&build("no thanks"), RunRequest { input_type: "any".into(), output_type: "any".into(), ..RunRequest::default() }).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-F"), "no thanks");
    assert!(!resp.outputs[0].outputs.iter().any(|r| r.component_id == "ChatOutput-T" && !r.messages.is_empty()));
}

#[tokio::test]
async fn loop_runs_the_body_per_item_and_aggregates() {
    let opts = BuiltinOptions::default();
    let (reg, engine) = setup(&opts);
    let data = Fb::new(&reg)
        .node("TextInput-1", "TextInput")
        .node("SplitText-1", "SplitText")
        .node("LoopComponent-1", "LoopComponent")
        .node("ParserComponent-1", "ParserComponent")
        .node("ChatOutput-1", "ChatOutput")
        .val("TextInput-1", "input_value", json!("a\nb\nc"))
        .val("SplitText-1", "separator", json!("\n"))
        .val("SplitText-1", "chunk_size", json!(1))
        .val("SplitText-1", "chunk_overlap", json!(0))
        .val("ParserComponent-1", "pattern", json!("<{text}>"))
        .edge("TextInput-1", "text", "SplitText-1", "data_inputs")
        .edge("SplitText-1", "dataframe", "LoopComponent-1", "data")
        .edge("LoopComponent-1", "item", "ParserComponent-1", "input_data")
        .loop_edge("ParserComponent-1", "parsed_text", "LoopComponent-1", "item")
        .edge("LoopComponent-1", "done", "ChatOutput-1", "input_value")
        .data();
    let resp = engine.run(&data, RunRequest { input_type: "any".into(), output_type: "any".into(), ..RunRequest::default() }).await.unwrap();
    let t = out_text(&resp, "ChatOutput-1");
    for item in ["<a>", "<b>", "<c>"] {
        assert!(t.contains(item), "missing {item} in {t}");
    }
}

#[tokio::test]
async fn agent_calls_the_calculator_tool_and_streams_the_answer() {
    let fake = Arc::new(FakeChatModel::new(vec![
        Response::tool_calls(vec![ToolCall::new("c1", "calculator_component", json!({"expression": "6*7"}))]),
        Response::text("The answer is 42."),
    ]));
    let opts = fake_opts(fake.clone());
    let (reg, engine) = setup(&opts);
    let data = Fb::new(&reg)
        .node("ChatInput-1", "ChatInput")
        .node("Agent-1", "Agent")
        .node("CalculatorComponent-1", "CalculatorComponent")
        .node("ChatOutput-1", "ChatOutput")
        .tool_mode("CalculatorComponent-1")
        .val("Agent-1", "provider", json!("Fake"))
        .val("Agent-1", "system_prompt", json!("Use the calculator."))
        .edge("ChatInput-1", "message", "Agent-1", "input_value")
        .edge("CalculatorComponent-1", "component_as_tool", "Agent-1", "tools")
        .edge("Agent-1", "response", "ChatOutput-1", "input_value")
        .data();
    let resp = engine.run(&data, RunRequest::with_input("What is 6*7?")).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-1"), "The answer is 42.");
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].tools.iter().any(|t| t.name == "calculator_component"));
    let tool_msg = reqs[1].messages.iter().find(|m| m.role == nexura_core::Role::Tool).expect("tool result sent back to the model");
    assert!(tool_msg.text().contains("42"), "{}", tool_msg.text());
    assert!(reqs[0].messages[0].text().contains("Use the calculator."));
}

#[tokio::test]
async fn sub_flow_runs_another_flow_through_the_loader() {
    let opts0 = BuiltinOptions::default();
    let (reg0, _e0) = setup(&opts0);
    let inner = Fb::new(&reg0).node("ChatInput-i", "ChatInput").node("ChatOutput-i", "ChatOutput").edge("ChatInput-i", "message", "ChatOutput-i", "input_value").data();
    let mut inner_doc = FlowDoc::from_graph("inner", inner);
    inner_doc.id = Maybe::Value("inner-id".into());
    let opts = BuiltinOptions::default().with_flows(Arc::new(StaticFlowLoader::new().with_flow(inner_doc)));
    let (reg, engine) = setup(&opts);
    let data = Fb::new(&reg)
        .node("ChatInput-1", "ChatInput")
        .node("RunFlow-1", "RunFlow")
        .node("ChatOutput-1", "ChatOutput")
        .val("RunFlow-1", "flow_name_selected", json!("inner"))
        .edge("ChatInput-1", "message", "RunFlow-1", "input_value")
        .edge("RunFlow-1", "run_outputs", "ChatOutput-1", "input_value")
        .data();
    let resp = engine.run(&data, RunRequest::with_input("ping")).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-1"), "ping");
}

/// Variables per user, as a multi-user host's shared resolver.
struct UserVars;

#[async_trait::async_trait]
impl weftra_core::component::VariableResolver for UserVars {
    async fn resolve(&self, _name: &str) -> Option<String> {
        None
    }
    async fn resolve_for(&self, user: Option<&str>, name: &str) -> Option<String> {
        (name == "MY_VAR").then(|| format!("{}-value", user.unwrap_or("nobody")))
    }
}

#[tokio::test]
async fn sub_flow_runs_as_the_parent_user() {
    let opts0 = BuiltinOptions::default();
    let (reg0, _e0) = setup(&opts0);
    let mut fb = Fb::new(&reg0).node("TextOutput-i", "TextOutput");
    {
        let f = fb.nd("TextOutput-i").data.frontend_mut().field_mut("input_value").unwrap();
        f.value = Maybe::Value(json!("MY_VAR"));
        f.load_from_db = Maybe::Value(true);
    }
    let mut inner_doc = FlowDoc::from_graph("inner", fb.data());
    inner_doc.id = Maybe::Value("inner-id".into());
    let opts = BuiltinOptions::default().with_flows(Arc::new(StaticFlowLoader::new().with_flow(inner_doc)));
    let reg = Arc::new(builtin_registry(opts.clone()));
    let engine = Arc::new(FlowEngine::new(reg.clone()).with_variables(Arc::new(UserVars)));
    opts.engine.bind(&engine);
    let data = Fb::new(&reg)
        .node("ChatInput-1", "ChatInput")
        .node("RunFlow-1", "RunFlow")
        .node("ChatOutput-1", "ChatOutput")
        .val("RunFlow-1", "flow_name_selected", json!("inner"))
        .edge("ChatInput-1", "message", "RunFlow-1", "input_value")
        .edge("RunFlow-1", "run_outputs", "ChatOutput-1", "input_value")
        .data();
    for user in ["alice", "bob"] {
        let resp = engine.run(&data, RunRequest { user_id: Some(user.into()), ..RunRequest::with_input("ping") }).await.unwrap();
        assert_eq!(out_text(&resp, "ChatOutput-1"), format!("{user}-value"));
    }
}

// ---------------------------------------------------------------------------------------------
// Langflow-style import
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn langflow_flow_json_binds_by_type_keys_and_runs_through_openai_on_a_mock_transport() {
    let mock = MockTransport::new();
    mock.push(MockResponse::json(
        200,
        json!({"id":"chatcmpl-1","model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Rust is a systems language."},"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":6,"total_tokens":15}}),
    ));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let reg = Arc::new(builtin_registry(opts));
    let vars = MapVariables([("OPENAI_API_KEY".to_owned(), "sk-test-123".to_owned())].into());
    let engine = FlowEngine::new(reg).with_variables(Arc::new(vars));
    let flow = FlowDoc::from_json_str(include_str!("fixtures/basic_prompting.json")).unwrap();
    // `Prompt` is an alias of `Prompt Template`
    assert_eq!(flow.data.nodes[1].component_type(), "Prompt");
    let resp = engine.run(&flow.data, RunRequest::with_input("What is Rust?")).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-Nn1Op"), "Rust is a systems language.");
    let req = mock.last_request().unwrap();
    assert_eq!(req.method, Method::Post);
    assert_eq!(req.url, "https://api.openai.com/v1/chat/completions");
    assert_eq!(req.header_value("authorization"), Some("Bearer sk-test-123"));
    let body = req.json_body().unwrap();
    assert_eq!(body["model"], "gpt-4o-mini");
    assert_eq!(body["messages"], json!([{"role":"system","content":"You are terse."},{"role":"user","content":"Answer in one short sentence: What is Rust?"}]));
    assert!((body["temperature"].as_f64().unwrap() - 0.1).abs() < 1e-6);
    // the secret never leaks into the run response
    assert!(!serde_json::to_string(&resp).unwrap().contains("sk-test-123"));
}

#[tokio::test]
async fn missing_api_key_variable_fails_with_the_variable_name_only() {
    let mock = MockTransport::new();
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let engine = FlowEngine::new(Arc::new(builtin_registry(opts)));
    let flow = FlowDoc::from_json_str(include_str!("fixtures/basic_prompting.json")).unwrap();
    let err = engine.run(&flow.data, RunRequest::with_input("hi")).await.unwrap_err().to_string();
    assert!(err.contains("OPENAI_API_KEY"), "{err}");
    assert!(mock.requests().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Component-level request assertions (MockTransport)
// ---------------------------------------------------------------------------------------------

fn inputs(pairs: Vec<(&str, FlowValue)>) -> IndexMap<String, FlowValue> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

async fn run_component(reg: &ComponentRegistry, ty: &str, output: &str, inp: IndexMap<String, FlowValue>) -> Result<FlowValue, weftra_core::ComponentError> {
    let ctx = ComponentContext::standalone(&format!("{ty}-1"), inp);
    reg.get(ty).unwrap().run_output(output, &ctx).await
}

#[tokio::test]
async fn url_component_follows_redirects_manually_and_extracts_text() {
    let mock = MockTransport::new();
    mock.push(MockResponse::text(301, "").with_header("location", "https://example.org/final"));
    mock.push(MockResponse::text(200, "<html><head><title>Hello</title></head><body><p>Body text</p></body></html>").with_header("content-type", "text/html"));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let v = run_component(&reg, "URLComponent", "page_results", inputs(vec![("urls", FlowValue::Text("example.org/start".into()))])).await.unwrap();
    let FlowValue::Table(t) = v else { panic!("table expected") };
    assert_eq!(t.rows.len(), 1);
    assert!(t.rows[0]["text"].as_str().unwrap().contains("Body text"));
    assert_eq!(t.rows[0]["source"], "https://example.org/final");
    let reqs = mock.requests();
    assert_eq!(reqs[0].url, "https://example.org/start");
    assert_eq!(reqs[1].url, "https://example.org/final");
}

#[tokio::test]
async fn url_component_blocks_private_hosts_and_never_calls_the_transport() {
    let mock = MockTransport::new();
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let e = run_component(&reg, "URLComponent", "page_results", inputs(vec![("urls", FlowValue::Text("http://169.254.169.254/latest".into())), ("continue_on_failure", FlowValue::Bool(false))])).await.unwrap_err();
    assert!(e.to_string().contains("blocked"), "{e}");
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn api_request_builds_the_request_from_fields_and_from_curl() {
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"ok": true})));
    mock.push(MockResponse::json(200, json!({"id": 7})));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let body = FlowValue::Json(json!([{"key": "name", "value": "x"}]));
    let headers = FlowValue::Json(json!([{"key": "X-Token", "value": "abc"}]));
    let v = run_component(
        &reg,
        "APIRequest",
        "data",
        inputs(vec![("url_input", "https://api.example.com/items".into()), ("method", "POST".into()), ("body", body), ("headers", headers), ("mode", "URL".into()), ("include_httpx_metadata", FlowValue::Bool(true))]),
    )
    .await
    .unwrap();
    let FlowValue::Data(d) = v else { panic!() };
    assert_eq!(d.data["result"], json!({"ok": true}));
    assert_eq!(d.data["status_code"], 200);
    let r = &mock.requests()[0];
    assert_eq!((r.method, r.url.as_str()), (Method::Post, "https://api.example.com/items"));
    assert_eq!(r.json_body().unwrap(), json!({"name": "x"}));
    assert_eq!(r.header_value("x-token"), Some("abc"));
    assert_eq!(r.header_value("content-type"), Some("application/json"));

    let curl = "curl -X PUT 'https://api.example.com/items/7' -H 'Authorization: Bearer t0k' -d '{\"a\":1}'";
    let v = run_component(&reg, "APIRequest", "data", inputs(vec![("curl_input", curl.into()), ("mode", "cURL".into())])).await.unwrap();
    let FlowValue::Data(d) = v else { panic!() };
    assert_eq!(d.data["result"], json!({"id": 7}));
    let r = &mock.requests()[1];
    assert_eq!((r.method, r.url.as_str()), (Method::Put, "https://api.example.com/items/7"));
    assert_eq!(r.header_value("authorization"), Some("Bearer t0k"));
    assert_eq!(r.json_body().unwrap(), json!({"a": 1}));
}

#[tokio::test]
async fn qdrant_component_ingests_and_searches_over_rest() {
    let mock = MockTransport::new();
    mock.route_always(Method::Get, "/collections/docs", MockResponse::json(200, json!({"result":{"config":{"params":{"vectors":{"size":16,"distance":"Cosine"}}}},"status":"ok"})));
    mock.route_always(Method::Put, "/collections/docs/points", MockResponse::json(200, json!({"result":{"status":"completed"},"status":"ok"})));
    mock.route_always(
        Method::Post,
        "/collections/docs/points/query",
        MockResponse::json(200, json!({"result":{"points":[{"id":"x","score":0.9,"payload":{"nexura_id":"a","text":"hello world","metadata":{"k":"v"}}}]},"status":"ok"})),
    );
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let embedder = opts.models.init_embedding_model("fake:e", &ProviderOptions::new().extra("dimensions", json!(16))).unwrap();
    let reg = builtin_registry(opts);
    let rows = FlowValue::Table(weftra_core::value::Table::from_rows(vec![[("text".to_owned(), json!("hello world"))].into_iter().collect()]));
    let v = run_component(
        &reg,
        "QdrantVectorStoreComponent",
        "search_results",
        inputs(vec![
            ("collection_name", "docs".into()),
            ("url", "http://qdrant.example:6333".into()),
            ("api_key", FlowValue::Secret(weftra_core::value::Secret::new("qd-key"))),
            ("embedding", FlowValue::Embeddings(embedder)),
            ("ingest_data", FlowValue::List(vec![rows])),
            ("search_query", "hello".into()),
            ("number_of_results", FlowValue::Number(3.into())),
        ]),
    )
    .await
    .unwrap();
    let FlowValue::List(l) = v else { panic!() };
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].to_text().unwrap(), "hello world");
    let reqs = mock.requests();
    let q = reqs.last().unwrap();
    assert_eq!(q.url, "http://qdrant.example:6333/collections/docs/points/query");
    assert_eq!(q.header_value("api-key"), Some("qd-key"));
    assert_eq!(q.json_body().unwrap()["limit"], 3);
    let up = reqs.iter().find(|r| r.method == Method::Put).unwrap();
    assert!(up.url.starts_with("http://qdrant.example:6333/collections/docs/points"));
}

#[tokio::test]
async fn chroma_component_talks_to_the_server_when_a_host_is_set() {
    let mock = MockTransport::new();
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let embedder = opts.models.init_embedding_model("fake:e", &ProviderOptions::new().extra("dimensions", json!(8))).unwrap();
    let reg = builtin_registry(opts);
    let _ = run_component(
        &reg,
        "Chroma",
        "search_results",
        inputs(vec![
            ("collection_name", "kb".into()),
            ("chroma_server_host", "chroma.example".into()),
            ("chroma_server_http_port", FlowValue::Number(9000.into())),
            ("embedding", FlowValue::Embeddings(embedder)),
            ("search_query", "q".into()),
        ]),
    )
    .await;
    let first = mock.requests().into_iter().next().expect("a request to the chroma server");
    assert!(first.url.starts_with("http://chroma.example:9000/api/v2/tenants/default_tenant/databases/default_database/collections"), "{}", first.url);
}

#[tokio::test]
async fn provider_components_build_exact_requests_for_anthropic_and_openai_compatible_presets() {
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"id":"m","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"hi from claude"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})));
    mock.push(MockResponse::json(200, json!({"id":"g","model":"llama","choices":[{"index":0,"message":{"role":"assistant","content":"hi from groq"},"finish_reason":"stop"}]})));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    let secret = |s: &str| FlowValue::Secret(weftra_core::value::Secret::new(s));
    let v = run_component(&reg, "AnthropicModel", "text_output", inputs(vec![("api_key", secret("ant-key")), ("input_value", "hello".into()), ("model_name", "claude-sonnet-4-5".into()), ("max_tokens", FlowValue::Number(256.into()))])).await.unwrap();
    assert_eq!(v.to_text().unwrap(), "hi from claude");
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://api.anthropic.com/v1/messages");
    assert_eq!(r.header_value("x-api-key"), Some("ant-key"));
    assert_eq!(r.json_body().unwrap()["max_tokens"], 256);
    let v = run_component(&reg, "GroqModel", "text_output", inputs(vec![("api_key", secret("gq-key")), ("input_value", "hello".into()), ("base_url", "https://api.groq.com".into())])).await.unwrap();
    assert_eq!(v.to_text().unwrap(), "hi from groq");
    let r = &mock.requests()[1];
    assert_eq!(r.url, "https://api.groq.com/openai/v1/chat/completions");
    assert_eq!(r.header_value("authorization"), Some("Bearer gq-key"));
}

// ---------------------------------------------------------------------------------------------
// Template defaults through the engine (provider presets)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "xai")]
#[tokio::test]
async fn xai_model_with_template_defaults_resolves_its_key_from_the_environment() {
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"id":"x1","model":"grok-2-latest","choices":[{"index":0,"message":{"role":"assistant","content":"hi from grok"},"finish_reason":"stop"}]})));
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let reg = Arc::new(builtin_registry(opts.clone()));
    let vars = MapVariables([("XAI_API_KEY".to_owned(), "xai-env-key".to_owned())].into());
    let engine = Arc::new(FlowEngine::new(reg.clone()).with_variables(Arc::new(vars)));
    opts.engine.bind(&engine);
    // every xAI field keeps its template default: base URL, model, temperature 0.1, seed 1, key from XAI_API_KEY
    let data = Fb::new(&reg)
        .node("ChatInput-1", "ChatInput")
        .node("xAIModel-1", "xAIModel")
        .node("ChatOutput-1", "ChatOutput")
        .edge("ChatInput-1", "message", "xAIModel-1", "input_value")
        .edge("xAIModel-1", "text_output", "ChatOutput-1", "input_value")
        .data();
    let resp = engine.run(&data, RunRequest::with_input("hello")).await.unwrap();
    assert_eq!(out_text(&resp, "ChatOutput-1"), "hi from grok");
    let req = mock.last_request().unwrap();
    assert_eq!(req.url, "https://api.x.ai/v1/chat/completions");
    assert_eq!(req.header_value("authorization"), Some("Bearer xai-env-key"));
    let body = req.json_body().unwrap();
    assert_eq!(body["model"], "grok-2-latest");
    assert_eq!(body["seed"], 1);
    assert!((body["temperature"].as_f64().unwrap() - 0.1).abs() < 1e-6);
}

#[cfg(feature = "xai")]
#[tokio::test]
async fn xai_template_default_key_names_the_missing_variable() {
    let mock = MockTransport::new();
    let opts = BuiltinOptions::default().with_transport(mock.clone().arc());
    let (reg, engine) = setup(&opts);
    let data = Fb::new(&reg)
        .node("ChatInput-1", "ChatInput")
        .node("xAIModel-1", "xAIModel")
        .node("ChatOutput-1", "ChatOutput")
        .edge("ChatInput-1", "message", "xAIModel-1", "input_value")
        .edge("xAIModel-1", "text_output", "ChatOutput-1", "input_value")
        .data();
    let err = engine.run(&data, RunRequest::with_input("hello")).await.unwrap_err().to_string();
    assert!(err.contains("XAI_API_KEY"), "{err}");
    assert!(mock.requests().is_empty());
}


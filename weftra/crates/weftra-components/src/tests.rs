//! Template shape tests: field names, wire types and outputs match the Langflow components.

use weftra_core::wire::FrontendNode;
use weftra_core::ComponentRegistry;
use serde_json::{json, Value};

use crate::*;

fn reg() -> ComponentRegistry {
    builtin_registry(BuiltinOptions::default())
}

fn node(r: &ComponentRegistry, ty: &str) -> FrontendNode {
    r.frontend_node(ty).unwrap_or_else(|| panic!("{ty} not registered"))
}

fn assert_field(n: &FrontendNode, name: &str, ty: &str, input_type: &str) {
    let f = n.field(name).unwrap_or_else(|| panic!("missing field {name}"));
    assert_eq!(f.type_name(), ty, "{name} wire type");
    assert_eq!(f.input_type.as_str(), Some(input_type), "{name} _input_type");
}

fn outputs(n: &FrontendNode) -> Vec<(String, Vec<String>)> {
    n.outputs().iter().map(|o| (o.name_str().to_owned(), o.types_slice().to_vec())).collect()
}

#[test]
fn every_component_renders_a_consistent_node() {
    let r = reg();
    assert!(r.len() > 45, "only {} components registered", r.len());
    for name in r.names() {
        let t = r.template(name).unwrap();
        let mut seen = std::collections::HashSet::new();
        for i in &t.inputs {
            assert!(seen.insert(i.name.clone()), "{name}: duplicate input {}", i.name);
            assert!(!["code", "_type"].contains(&i.name.as_str()), "{name}: reserved field name {}", i.name);
        }
        let mut seen = std::collections::HashSet::new();
        for o in &t.outputs {
            assert!(seen.insert(o.name.clone()), "{name}: duplicate output {}", o.name);
            assert!(!o.types.is_empty(), "{name}.{} has no types", o.name);
        }
        assert!(!t.outputs.is_empty(), "{name} has no outputs");
        let n = r.frontend_node(name).unwrap();
        assert_eq!(n.template_type(), Some("Component"));
        let v = serde_json::to_value(&n).unwrap();
        let back: FrontendNode = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), v, "{name} round trip");
    }
}

#[test]
fn langflow_type_keys_and_aliases_resolve() {
    let r = reg();
    for k in [
        "ChatInput", "ChatOutput", "TextInput", "TextOutput", "Prompt Template", "CombineText", "ParserComponent", "ParseData", "SplitText", "DataToDataFrame", "FilterData",
        "SelectData", "JSONCleaner", "RegexExtractorComponent", "TextOperations", "StructuredOutput", "LanguageModelComponent", "OpenAIModel", "AnthropicModel", "GoogleGenerativeAIModel",
        "OllamaModel", "GroqModel", "MistralModel", "DeepSeekModelComponent", "OpenRouterComponent", "AmazonBedrockModel", "CohereModel", "EmbeddingModel", "OpenAIEmbeddings",
        "Google Generative AI Embeddings", "OllamaEmbeddings", "CohereEmbeddings", "AmazonBedrockEmbeddings", "LocalDB", "Chroma", "QdrantVectorStoreComponent", "File", "Directory",
        "URLComponent", "APIRequest", "ConditionalRouter", "DataConditionalRouter", "LoopComponent", "Pass", "RunFlow", "SubFlow", "Agent", "CalculatorComponent", "CalculatorTool",
        "CurrentDate", "IDGenerator", "Memory", "StoreMessage", "TypeConverterComponent", "MessagetoData",
    ] {
        assert!(r.get(k).is_some(), "{k} is not registered");
    }
    for (alias, canonical) in [
        ("Prompt", "Prompt Template"), ("PromptComponent", "Prompt Template"), ("parser", "ParserComponent"), ("Loop", "LoopComponent"), ("If-Else", "ConditionalRouter"),
        ("URL", "URLComponent"), ("Calculator", "CalculatorComponent"), ("LanguageModel", "LanguageModelComponent"), ("Chroma DB", "Chroma"), ("Message History", "Memory"),
    ] {
        assert_eq!(r.canonical_name(alias), Some(canonical), "alias {alias}");
    }
}

#[test]
fn input_output_templates() {
    let r = reg();
    let n = node(&r, "ChatInput");
    assert_field(&n, "input_value", "str", "MultilineInput");
    assert_field(&n, "should_store_message", "bool", "BoolInput");
    assert_field(&n, "sender", "str", "DropdownInput");
    assert_eq!(n.field("sender").unwrap().options.get().unwrap(), &json!(["Machine", "User"]));
    assert_field(&n, "sender_name", "str", "MessageTextInput");
    assert_field(&n, "session_id", "str", "MessageTextInput");
    assert_eq!(outputs(&n), [("message".to_owned(), vec!["Message".to_owned()])]);
    assert_eq!(n.outputs()[0].method_str(), "message_response");
    let n = node(&r, "ChatOutput");
    assert_field(&n, "input_value", "other", "HandleInput");
    assert_eq!(n.field("input_value").unwrap().input_types_slice(), ["Data", "JSON", "DataFrame", "Table", "Message"]);
    assert_field(&n, "data_template", "str", "MessageTextInput");
    assert_eq!(n.field("sender").unwrap().value.get().unwrap(), "Machine");
    let n = node(&r, "TextInput");
    assert_eq!(outputs(&n)[0].0, "text");
    assert_eq!(outputs(&node(&r, "TextOutput"))[0].0, "text");
}

#[test]
fn prompt_template_fields_follow_the_template_variables() {
    let r = reg();
    let mut n = node(&r, "Prompt Template");
    assert_field(&n, "template", "prompt", "PromptInput");
    assert_field(&n, "use_double_brackets", "bool", "BoolInput");
    let c = r.get("Prompt Template").unwrap();
    c.update_build_config(&mut n, "template", &json!("Hi {name}, you asked {question}")).unwrap();
    for v in ["name", "question"] {
        let f = n.field(v).unwrap();
        assert_eq!(f.type_name(), "str");
        assert_eq!(f.input_types_slice(), ["Message", "Text"]);
        assert!(f.multiline.is_true());
    }
    assert_eq!(n.custom_fields.get().unwrap(), &json!({"template": ["name", "question"]}));
    // removing a variable removes its field
    c.update_build_config(&mut n, "template", &json!("Only {question}")).unwrap();
    assert!(n.field("name").is_none() && n.field("question").is_some());
    // double-bracket mode switches the field type and re-derives variables
    n.field_mut("template").unwrap().value = Value::from("A {{x}} and {y}").into();
    c.update_build_config(&mut n, "use_double_brackets", &json!(true)).unwrap();
    assert_eq!(n.field("template").unwrap().type_name(), "mustache");
    assert!(n.field("x").is_some() && n.field("y").is_none() && n.field("question").is_none());
    // malformed f-string templates are rejected
    assert!(c.update_build_config(&mut node(&r, "Prompt Template"), "template", &json!("broken {")).is_err());
}

#[test]
fn model_templates() {
    let r = reg();
    let n = node(&r, "LanguageModelComponent");
    assert_field(&n, "model", "model", "ModelInput");
    assert_eq!(n.field("model").unwrap().input_types_slice(), ["LanguageModel"]);
    assert_field(&n, "api_key", "str", "SecretStrInput");
    assert!(n.field("api_key").unwrap().is_secret() && n.field("api_key").unwrap().is_load_from_db());
    assert_field(&n, "input_value", "str", "MessageInput");
    assert_field(&n, "system_message", "str", "MultilineInput");
    assert_field(&n, "stream", "bool", "BoolInput");
    assert_field(&n, "temperature", "slider", "SliderInput");
    assert_field(&n, "max_tokens", "int", "IntInput");
    assert_field(&n, "provider", "str", "DropdownInput");
    assert!(n.field("provider").unwrap().options.get().unwrap().as_array().unwrap().iter().any(|o| o == "Anthropic"));
    assert_eq!(outputs(&n), [("text_output".to_owned(), vec!["Message".to_owned()]), ("model_output".to_owned(), vec!["LanguageModel".to_owned()])]);
    assert_eq!(n.outputs()[0].method_str(), "text_response");
    assert_eq!(n.outputs()[1].method_str(), "build_model");
    for (ty, fields) in [
        ("OpenAIModel", vec!["model_name", "api_key", "openai_api_base", "temperature", "max_tokens", "seed", "json_mode", "model_kwargs"]),
        ("AnthropicModel", vec!["model_name", "api_key", "base_url", "temperature", "max_tokens"]),
        ("GoogleGenerativeAIModel", vec!["model_name", "api_key", "max_output_tokens", "top_p", "top_k", "temperature"]),
        ("OllamaModel", vec!["base_url", "model_name", "api_key", "temperature", "num_ctx"]),
        ("GroqModel", vec!["api_key", "base_url", "max_tokens", "temperature", "model_name"]),
        ("MistralModel", vec!["model_name", "mistral_api_base", "api_key", "temperature", "random_seed"]),
        ("DeepSeekModelComponent", vec!["model_name", "api_base", "api_key", "temperature"]),
        ("OpenRouterComponent", vec!["api_key", "model_name", "temperature"]),
        ("AmazonBedrockModel", vec!["model_id", "aws_access_key_id", "aws_secret_access_key", "aws_session_token", "region_name", "endpoint_url"]),
        ("CohereModel", vec!["cohere_api_key", "temperature"]),
    ] {
        let n = node(&r, ty);
        for f in fields.iter().chain(["input_value", "system_message", "stream"].iter()) {
            assert!(n.field(f).is_some(), "{ty} lacks {f}");
        }
        let names: Vec<String> = outputs(&n).into_iter().map(|o| o.0).collect();
        assert_eq!(names, ["text_output", "model_output"], "{ty}");
    }
    assert!(node(&r, "OpenAIModel").field("api_key").unwrap().is_secret());
    assert_eq!(node(&r, "OpenAIModel").field("api_key").unwrap().value.get().unwrap(), "OPENAI_API_KEY");
}

#[test]
fn embedding_and_vector_store_templates() {
    let r = reg();
    for ty in ["EmbeddingModel", "OpenAIEmbeddings", "Google Generative AI Embeddings", "OllamaEmbeddings", "CohereEmbeddings", "AmazonBedrockEmbeddings"] {
        assert_eq!(outputs(&node(&r, ty)), [("embeddings".to_owned(), vec!["Embeddings".to_owned()])], "{ty}");
    }
    assert_field(&node(&r, "EmbeddingModel"), "model", "model", "ModelInput");
    assert!(node(&r, "OpenAIEmbeddings").field("openai_api_key").unwrap().is_secret());
    for ty in ["LocalDB", "Chroma", "QdrantVectorStoreComponent"] {
        let n = node(&r, ty);
        assert_field(&n, "ingest_data", "other", "HandleInput");
        assert!(n.field("ingest_data").unwrap().is_list_field());
        assert_eq!(n.field("ingest_data").unwrap().input_types_slice(), ["Data", "DataFrame", "Table"]);
        assert_field(&n, "search_query", "query", "QueryInput");
        assert_field(&n, "embedding", "other", "HandleInput");
        assert_field(&n, "number_of_results", "int", "IntInput");
        assert_field(&n, "search_type", "str", "DropdownInput");
        assert_eq!(n.field("search_type").unwrap().options.get().unwrap(), &json!(["Similarity", "MMR"]));
        let o = outputs(&n);
        assert_eq!(o[0].0, "search_results");
        assert_eq!(o[1].0, "dataframe");
        assert!(o.iter().any(|(n, t)| n == "vector_store" && t == &["VectorStore"]));
        assert!(o.iter().any(|(n, t)| n == "retriever" && t == &["Retriever"]));
    }
    let q = node(&r, "QdrantVectorStoreComponent");
    for f in ["collection_name", "host", "port", "grpc_port", "api_key", "prefix", "timeout", "path", "url", "distance_func", "content_payload_key", "metadata_payload_key"] {
        assert!(q.field(f).is_some(), "qdrant lacks {f}");
    }
    assert!(node(&r, "Chroma").field("chroma_server_host").is_some());
}

#[test]
fn processing_data_and_logic_templates() {
    let r = reg();
    let n = node(&r, "ParserComponent");
    assert_field(&n, "input_data", "other", "HandleInput");
    assert_field(&n, "mode", "tab", "TabInput");
    assert_field(&n, "pattern", "str", "MultilineInput");
    assert_eq!(outputs(&n)[0].0, "parsed_text");
    let n = node(&r, "ParseData");
    assert_field(&n, "data", "other", "DataInput");
    assert_eq!(outputs(&n).iter().map(|o| o.0.as_str()).collect::<Vec<_>>(), ["text", "data_list"]);
    let n = node(&r, "SplitText");
    for (f, ty) in [("data_inputs", "other"), ("chunk_overlap", "int"), ("chunk_size", "int"), ("separator", "str"), ("text_key", "str"), ("keep_separator", "str"), ("clean_output", "bool")] {
        assert_eq!(n.field(f).unwrap().type_name(), ty, "{f}");
    }
    assert_eq!(outputs(&n), [("dataframe".to_owned(), vec!["DataFrame".to_owned(), "Table".to_owned()])]);
    assert_eq!(outputs(&node(&r, "CombineText"))[0].0, "combined_text");
    assert_eq!(outputs(&node(&r, "RegexExtractorComponent")).iter().map(|o| o.0.as_str()).collect::<Vec<_>>(), ["data", "text"]);
    assert_eq!(outputs(&node(&r, "JSONCleaner"))[0].0, "output");
    assert_eq!(outputs(&node(&r, "StructuredOutput")).iter().map(|o| o.0.as_str()).collect::<Vec<_>>(), ["structured_output", "dataframe_output"]);
    assert_field(&node(&r, "StructuredOutput"), "output_schema", "table", "TableInput");
    let n = node(&r, "ConditionalRouter");
    for f in ["input_text", "operator", "match_text", "case_sensitive", "true_case_message", "false_case_message", "max_iterations", "default_route"] {
        assert!(n.field(f).is_some(), "router lacks {f}");
    }
    assert!(n.outputs().iter().all(|o| o.group_outputs.is_true()));
    assert_eq!(outputs(&n).iter().map(|o| o.0.as_str()).collect::<Vec<_>>(), ["true_result", "false_result"]);
    let n = node(&r, "LoopComponent");
    assert!(n.outputs()[0].is_loop_output());
    assert_eq!(n.outputs()[0].name_str(), "item");
    assert_eq!(n.outputs()[0].loop_types.as_slice(), ["Message"]);
    assert_eq!(n.outputs()[1].name_str(), "done");
    assert_field(&n, "data", "other", "HandleInput");
    let n = node(&r, "File");
    assert_field(&n, "path", "file", "FileInput");
    assert_eq!(outputs(&n).iter().map(|o| o.0.as_str()).collect::<Vec<_>>(), ["message", "dataframe", "json", "path"]);
    assert_eq!(outputs(&node(&r, "URLComponent")).iter().map(|o| o.0.as_str()).collect::<Vec<_>>(), ["page_results", "raw_results"]);
    assert_eq!(outputs(&node(&r, "APIRequest"))[0].0, "data");
    assert_eq!(outputs(&node(&r, "Directory"))[0].0, "dataframe");
}

#[test]
fn agent_memory_and_tool_templates() {
    let r = reg();
    let n = node(&r, "Agent");
    assert_field(&n, "tools", "other", "HandleInput");
    assert!(n.field("tools").unwrap().is_list_field());
    assert_eq!(n.field("tools").unwrap().input_types_slice(), ["Tool"]);
    assert_field(&n, "system_prompt", "str", "MultilineInput");
    assert_field(&n, "model", "model", "ModelInput");
    assert_field(&n, "input_value", "str", "MessageInput");
    for f in ["api_key", "n_messages", "max_iterations", "handle_parsing_errors", "stream", "add_current_date_tool", "add_calculator_tool", "output_schema"] {
        assert!(n.field(f).is_some(), "agent lacks {f}");
    }
    assert_eq!(outputs(&n)[0], ("response".to_owned(), vec!["Message".to_owned()]));
    assert_eq!(outputs(&n)[1].0, "structured_response");
    let n = node(&r, "Memory");
    for f in ["mode", "message", "memory", "sender_type", "sender", "sender_name", "n_messages", "session_id", "order", "template"] {
        assert!(n.field(f).is_some(), "memory lacks {f}");
    }
    assert_eq!(outputs(&n)[0].0, "messages_text");
    let calc = r.template("CalculatorComponent").unwrap();
    assert!(calc.has_tool_mode(), "the calculator must be usable as a tool");
    assert_eq!(outputs(&node(&r, "CalculatorTool"))[0], ("api_build_tool".to_owned(), vec!["Tool".to_owned()]));
    assert!(r.template("CurrentDate").unwrap().has_tool_mode());
    assert!(r.template("APIRequest").unwrap().has_tool_mode());
    assert_eq!(outputs(&node(&r, "IDGenerator"))[0].0, "id");
}

#[test]
fn features_gate_providers() {
    let avail = Provider::available();
    assert!(avail.contains(&Provider::Fake));
    assert_eq!(avail.contains(&Provider::Groq), cfg!(feature = "openai"));
    assert_eq!(avail.contains(&Provider::Bedrock), cfg!(feature = "bedrock"));
    let r = reg();
    assert_eq!(r.get("GroqModel").is_some(), cfg!(feature = "openai"));
    assert_eq!(r.get("AnthropicModel").is_some(), cfg!(feature = "anthropic"));
}

#[tokio::test]
async fn processing_components_behave() {
    use indexmap::IndexMap;
    use weftra_core::value::{Data, Table};
    use weftra_core::{ComponentContext, FlowValue};
    let r = reg();
    let run = |ty: &'static str, out: &'static str, inp: Vec<(&'static str, FlowValue)>| {
        let r = &r;
        async move {
            let ctx = ComponentContext::standalone("X-1", inp.into_iter().map(|(k, v)| (k.to_owned(), v)).collect::<IndexMap<_, _>>());
            r.get(ty).unwrap().run_output(out, &ctx).await
        }
    };
    let rows = FlowValue::Table(Table::from_rows(vec![
        [("name".to_owned(), json!("a")), ("n".to_owned(), json!(1))].into_iter().collect(),
        [("name".to_owned(), json!("b")), ("n".to_owned(), json!(2))].into_iter().collect(),
    ]));
    assert_eq!(run("ParserComponent", "parsed_text", vec![("input_data", rows.clone()), ("pattern", "{name}={n}".into()), ("sep", "; ".into())]).await.unwrap().to_text().unwrap(), "a=1; b=2");
    let FlowValue::List(l) = run("ParseData", "data_list", vec![("data", FlowValue::List(vec![FlowValue::Data(Data::from_text("x"))])), ("template", "<{text}>".into())]).await.unwrap() else { panic!() };
    assert_eq!(l[0].to_text().unwrap(), "<x>");
    assert_eq!(run("CombineText", "combined_text", vec![("text1", "a".into()), ("text2", "b".into()), ("delimiter", "-".into())]).await.unwrap().to_text().unwrap(), "a-b");
    assert_eq!(run("JSONCleaner", "output", vec![("json_str", "```json\n{\"a\": 1}\n```".into()), ("validate_json", FlowValue::Bool(true))]).await.unwrap().to_text().unwrap(), "{\"a\":1}");
    assert!(run("JSONCleaner", "output", vec![("json_str", "{oops".into()), ("validate_json", FlowValue::Bool(true))]).await.is_err());
    let FlowValue::Data(d) = run("RegexExtractorComponent", "data", vec![("input_text", "id=42 id=7".into()), ("pattern", r"id=(\d+)".into())]).await.unwrap() else { panic!() };
    assert_eq!(d.data["matches"], json!(["42", "7"]));
    assert!(run("RegexExtractorComponent", "data", vec![("input_text", "x".into()), ("pattern", "(".into())]).await.is_err());
    let op = |name: &str| FlowValue::Json(json!([{"name": name}]));
    assert_eq!(run("TextOperations", "text", vec![("text_input", "Hello big world".into()), ("operation", op("Word Count"))]).await.unwrap().to_text().unwrap(), "words: 3, characters: 15, lines: 1");
    assert_eq!(run("TextOperations", "text", vec![("text_input", "abc".into()), ("operation", op("Case Conversion")), ("case_type", "uppercase".into())]).await.unwrap().to_text().unwrap(), "ABC");
    assert_eq!(run("SelectData", "selected_data", vec![("data_list", FlowValue::List(vec![FlowValue::Data(Data::from_text("p")), FlowValue::Data(Data::from_text("q"))])), ("data_index", FlowValue::Number(1.into()))]).await.unwrap().to_text().unwrap(), "q");
    assert!(run("SelectData", "selected_data", vec![("data_list", FlowValue::List(vec![])), ("data_index", FlowValue::Number(0.into()))]).await.is_err());
    let FlowValue::Table(t) = run("SplitText", "dataframe", vec![("data_inputs", FlowValue::Message(weftra_core::value::LfMessage::new("one two three four"))), ("chunk_size", FlowValue::Number(9.into())), ("chunk_overlap", FlowValue::Number(0.into())), ("separator", " ".into())]).await.unwrap() else { panic!() };
    assert!(t.rows.len() >= 2 && t.rows.iter().all(|r| r["text"].as_str().unwrap().len() <= 9), "{:?}", t.rows);
    assert_eq!(crate::agent::schema_from_rows(&[[("name".to_owned(), json!("tags")), ("type".to_owned(), json!("str")), ("multiple".to_owned(), json!("True"))].into_iter().collect()]).unwrap()["properties"]["tags"], json!({"type": "array", "items": {"type": "string"}}));
}

/// Langflow exports unset int fields as `0`: `dimensions: 0` and `chunk_size` must reach the provider as
/// "not set" and as the batch size respectively (regression: `0` used to become `dimensions: 1`).
#[cfg(feature = "openai")]
#[tokio::test]
async fn embedding_model_zero_dimensions_means_unset_and_chunk_size_batches() {
    use indexmap::IndexMap;
    use nexura_core::http::{Method, MockResponse, MockTransport};
    use weftra_core::{ComponentContext, FlowValue};
    let mock = MockTransport::new();
    let vecs = |n: usize| json!({"object": "list", "data": (0..n).map(|i| json!({"object": "embedding", "index": i, "embedding": [0.6, 0.8]})).collect::<Vec<_>>(), "model": "m"});
    mock.route(Method::Post, "/embeddings", MockResponse::json(200, vecs(2)));
    mock.route(Method::Post, "/embeddings", MockResponse::json(200, vecs(1)));
    let r = crate::builtin_registry(crate::BuiltinOptions::default().with_transport(mock.clone().arc()));
    let inputs: IndexMap<String, FlowValue> = [
        ("provider", FlowValue::from("OpenAI Compatible")),
        ("model_name", "mock-embed".into()),
        ("api_base", "http://127.0.0.1:1/v1".into()),
        ("api_key", "sk-test".into()),
        ("dimensions", FlowValue::Json(json!(0))),
        ("chunk_size", FlowValue::Json(json!(2))),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    let ctx = ComponentContext::standalone("E-1", inputs);
    let FlowValue::Embeddings(e) = r.get("EmbeddingModel").unwrap().run_output("embeddings", &ctx).await.unwrap() else { panic!("embeddings expected") };
    let out = e.embed(&["a".into(), "b".into(), "c".into()], nexura_core::EmbedPurpose::Document, &nexura_core::ExecutionContext::new()).await.unwrap();
    assert_eq!(out.vectors.len(), 3);
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2, "chunk_size 2 batches 3 inputs into 2 requests");
    let body = reqs[0].json_body().unwrap();
    assert!(body.get("dimensions").is_none(), "dimensions 0 must not be sent: {body}");
    assert_eq!(body["input"], json!(["a", "b"]));
}

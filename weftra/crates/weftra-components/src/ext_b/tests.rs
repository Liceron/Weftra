//! Behaviour tests of slice (b): exact requests on `MockTransport`, the model override, secrets in errors.

use indexmap::IndexMap;
use nexura_core::http::{Method, MockResponse, MockTransport};
use nexura_core::{EmbedPurpose, ExecutionContext};
use weftra_core::value::{Data, Secret};
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, FlowValue};
use serde_json::{json, Value};

use crate::*;

type Case3 = (&'static str, Vec<(&'static str, FlowValue)>, &'static str);
type Case4 = (&'static str, Vec<(&'static str, FlowValue)>, &'static str, &'static str);

fn secret(s: &str) -> FlowValue {
    FlowValue::Secret(Secret::new(s))
}

fn inputs(pairs: Vec<(&str, FlowValue)>) -> IndexMap<String, FlowValue> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

async fn run(reg: &ComponentRegistry, ty: &str, output: &str, inp: IndexMap<String, FlowValue>) -> Result<FlowValue, ComponentError> {
    let ctx = ComponentContext::standalone(&format!("{ty}-1"), inp);
    reg.get(ty).unwrap().run_output(output, &ctx).await
}

fn mock_reg() -> (MockTransport, ComponentRegistry) {
    let mock = MockTransport::new();
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()));
    (mock, reg)
}

fn chat_ok(text: &str) -> MockResponse {
    MockResponse::json(200, json!({"id":"c1","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}))
}

fn emb_ok() -> MockResponse {
    MockResponse::json(200, json!({"object":"list","model":"m","data":[{"object":"embedding","index":0,"embedding":[0.5,0.25]}],"usage":{"prompt_tokens":1,"total_tokens":1}}))
}

async fn embed(v: FlowValue, purpose: EmbedPurpose) -> Vec<Vec<f32>> {
    let FlowValue::Embeddings(e) = v else { panic!("embeddings handle expected") };
    e.embed(&["hello".to_owned()], purpose, &ExecutionContext::new()).await.unwrap().vectors
}

fn body(r: &nexura_core::http::HttpRequest) -> Value {
    r.json_body().unwrap_or_else(|| panic!("no json body on {}", r.url))
}

#[tokio::test]
async fn openai_compatible_chat_components_post_to_their_vendor_hosts() {
    let cases: Vec<Case3> = vec![
        ("AIMLModel", vec![("api_key", secret("k-aiml")), ("model_name", "gpt-4o".into())], "https://api.aimlapi.com/v1/chat/completions"),
        ("CometAPIModel", vec![("api_key", secret("k-comet")), ("model_name", "gpt-5-mini".into())], "https://api.cometapi.com/v1/chat/completions"),
        ("EmpirioLabsModel", vec![("api_key", secret("k-emp")), ("model_name", "emp-1".into())], "https://api.empiriolabs.ai/v1/chat/completions"),
        ("Maritalk", vec![("api_key", secret("k-mari")), ("model_name", "sabia-2-small".into())], "https://chat.maritaca.ai/api/chat/completions"),
        ("NovitaModel", vec![("api_key", secret("k-nov")), ("model_name", "deepseek/deepseek-r1".into())], "https://api.novita.ai/v3/openai/chat/completions"),
        ("SambaNovaModel", vec![("api_key", secret("k-samba")), ("model_name", "Meta-Llama-3.3-70B-Instruct".into())], "https://api.sambanova.ai/v1/chat/completions"),
        ("LMStudioModel", vec![("model_name", "local-model".into())], "http://localhost:1234/v1/chat/completions"),
        ("LiteLLMProxyModel", vec![("api_key", secret("k-lite")), ("api_base", "http://proxy.example:4000/v1".into()), ("model_name", "my-alias".into())], "http://proxy.example:4000/v1/chat/completions"),
        ("BaiduQianfanChatModel", vec![("qianfan_ak", secret("k-qf")), ("model", "ERNIE-4.0-8K".into())], "https://qianfan.baidubce.com/v2/chat/completions"),
        ("OrcaRouterComponent", vec![("api_key", secret("k-orca")), ("model_name", "orca/x".into())], "https://api.orcarouter.ai/v1/chat/completions"),
    ];
    for (key, mut extra, url) in cases {
        let (mock, reg) = mock_reg();
        mock.push(chat_ok("pong"));
        extra.push(("input_value", "ping".into()));
        let v = run(&reg, key, "text_output", inputs(extra)).await.unwrap_or_else(|e| panic!("{key}: {e}"));
        assert_eq!(v.to_text().unwrap(), "pong", "{key}");
        let r = &mock.requests()[0];
        assert_eq!(r.url, url, "{key}");
        if key != "LMStudioModel" {
            assert!(r.header_value("authorization").is_some_and(|a| a.starts_with("Bearer k-")), "{key} bearer key");
        }
        assert_eq!(body(r)["messages"][0]["content"], "ping", "{key}");
    }
}

#[tokio::test]
async fn catalog_chat_settings_reach_the_request() {
    let (mock, reg) = mock_reg();
    mock.push(chat_ok("ok"));
    run(
        &reg,
        "NovitaModel",
        "text_output",
        inputs(vec![("api_key", secret("k")), ("model_name", "deepseek/deepseek-r1".into()), ("max_tokens", FlowValue::Number(64.into())), ("seed", FlowValue::Number(3.into())), ("json_mode", FlowValue::Bool(true)), ("model_kwargs", FlowValue::Json(json!({"top_k": 5}))), ("input_value", "x".into())]),
    )
    .await
    .unwrap();
    let r = &mock.requests()[0];
    let b = body(r);
    assert_eq!(b["model"], "deepseek/deepseek-r1");
    assert_eq!(b["max_tokens"], 64);
    assert_eq!(b["seed"], 3);
    assert_eq!(b["response_format"], json!({"type": "json_object"}));
    assert_eq!(b["top_k"], 5);
    assert_eq!(r.header_value("x-novita-source"), Some("nexura"));
}

#[tokio::test]
async fn compat_embeddings_post_to_their_vendor_hosts() {
    let cases: Vec<Case4> = vec![
        ("AIMLEmbeddings", vec![("aiml_api_key", secret("k-aiml")), ("model_name", "text-embedding-3-small".into())], "https://api.aimlapi.com/v1/embeddings", "Bearer k-aiml"),
        (
            "CloudflareWorkersAIEmbeddings",
            vec![("account_id", "acc123".into()), ("api_token", secret("k-cf")), ("model_name", "@cf/baai/bge-base-en-v1.5".into())],
            "https://api.cloudflare.com/client/v4/accounts/acc123/ai/v1/embeddings",
            "Bearer k-cf",
        ),
        ("LMStudioEmbeddingsComponent", vec![("model", "nomic".into()), ("base_url", "http://lm.example:1234/v1".into())], "http://lm.example:1234/v1/embeddings", "Bearer lm-studio"),
        ("MistalAIEmbeddings", vec![("mistral_api_key", secret("k-mi")), ("model", "mistral-embed".into())], "https://api.mistral.ai/v1/embeddings", "Bearer k-mi"),
    ];
    for (key, extra, url, auth) in cases {
        let (mock, reg) = mock_reg();
        mock.push(emb_ok());
        let v = run(&reg, key, "embeddings", inputs(extra)).await.unwrap_or_else(|e| panic!("{key}: {e}"));
        assert_eq!(embed(v, EmbedPurpose::Document).await, vec![vec![0.5, 0.25]], "{key}");
        let r = &mock.requests()[0];
        assert_eq!(r.url, url, "{key}");
        assert_eq!(r.header_value("authorization"), Some(auth), "{key}");
        assert_eq!(body(r)["input"], json!(["hello"]), "{key}");
    }
}

#[tokio::test]
async fn model_override_replaces_every_slice_b_model_and_embedding_without_keys() {
    let reg = builtin_registry(BuiltinOptions::default().with_model_override("fake"));
    for key in ["AIMLModel", "CometAPIModel", "EmpirioLabsModel", "Maritalk", "NovitaModel", "SambaNovaModel", "LMStudioModel", "LiteLLMProxyModel", "BaiduQianfanChatModel", "OrcaRouterComponent", "IBMwatsonxModel", "AmazonBedrockConverseModel"] {
        let v = run(&reg, key, "text_output", inputs(vec![("input_value", "hi".into())])).await.unwrap_or_else(|e| panic!("{key}: {e}"));
        assert!(!v.to_text().unwrap().is_empty(), "{key}");
    }
    for key in ["AIMLEmbeddings", "CloudflareWorkersAIEmbeddings", "LMStudioEmbeddingsComponent", "MistalAIEmbeddings", "WatsonxEmbeddingsComponent", "HuggingFaceInferenceAPIEmbeddings", "TwelveLabsTextEmbeddings", "TwelveLabsVideoEmbeddings"] {
        let v = run(&reg, key, "embeddings", inputs(vec![])).await.unwrap_or_else(|e| panic!("{key}: {e}"));
        assert!(!embed(v, EmbedPurpose::Document).await[0].is_empty(), "{key}");
    }
    // the older model components honour it too
    for key in ["OpenAIModel", "GroqModel", "AzureOpenAIModel", "xAIModel", "VertexAiModel"] {
        run(&reg, key, "text_output", inputs(vec![("input_value", "hi".into())])).await.unwrap_or_else(|e| panic!("{key}: {e}"));
    }
    for key in ["OpenAIEmbeddings", "AzureOpenAIEmbeddings", "NVIDIAEmbeddingsComponent", "VertexAIEmbeddings"] {
        run(&reg, key, "embeddings", inputs(vec![])).await.unwrap_or_else(|e| panic!("{key}: {e}"));
    }
}

#[tokio::test]
async fn missing_keys_are_reported_without_values() {
    let (_m, reg) = mock_reg();
    for key in ["AIMLModel", "CometAPIModel", "NovitaModel", "SambaNovaModel", "LiteLLMProxyModel", "BaiduQianfanChatModel", "OrcaRouterComponent", "IBMwatsonxModel"] {
        let e = run(&reg, key, "text_output", inputs(vec![("input_value", "hi".into()), ("model_name", "m".into()), ("api_base", "http://x/v1".into())])).await.err().unwrap_or_else(|| panic!("{key} must fail without a key")).to_string();
        assert!(e.to_lowercase().contains("key"), "{key}: {e}");
    }
}

#[tokio::test]
async fn http_error_bodies_never_echo_the_key() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::text(401, "bad key sk-TOPSECRET123"));
    let e = run(&reg, "AIMLModel", "text_output", inputs(vec![("api_key", secret("sk-TOPSECRET123")), ("model_name", "gpt-4o".into()), ("input_value", "x".into())])).await.err().unwrap().to_string();
    assert!(!e.contains("TOPSECRET"), "{e}");
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::text(500, "oops sk-TOPSECRET123"));
    let v = run(&reg, "TwelveLabsTextEmbeddings", "embeddings", inputs(vec![("api_key", secret("sk-TOPSECRET123"))])).await.unwrap();
    let FlowValue::Embeddings(m) = v else { panic!() };
    let e = m.embed(&["x".into()], EmbedPurpose::Document, &ExecutionContext::new()).await.err().unwrap().to_string();
    assert!(!e.contains("TOPSECRET"), "{e}");
}

fn iam_ok() -> MockResponse {
    MockResponse::json(200, json!({"access_token":"iam-tok","token_type":"Bearer","expires_in":3600,"expiration":4102444800i64}))
}

#[tokio::test]
async fn watsonx_chat_exchanges_the_iam_token_then_posts_the_chat() {
    let (mock, reg) = mock_reg();
    mock.route(Method::Post, "/identity/token", iam_ok());
    mock.push(chat_ok("from granite"));
    let v = run(
        &reg,
        "IBMwatsonxModel",
        "text_output",
        inputs(vec![("api_key", secret("ibm-key")), ("base_url", "https://eu-de.ml.cloud.ibm.com".into()), ("project_id", "proj-1".into()), ("model_name", "ibm/granite-3-8b-instruct".into()), ("input_value", "hi".into())]),
    )
    .await
    .unwrap();
    assert_eq!(v.to_text().unwrap(), "from granite");
    let reqs = mock.requests();
    assert!(reqs[0].url.contains("/identity/token"));
    assert!(reqs[1].url.starts_with("https://eu-de.ml.cloud.ibm.com/ml/v1/"), "{}", reqs[1].url);
    assert_eq!(reqs[1].header_value("authorization"), Some("Bearer iam-tok"));
    let b = body(&reqs[1]);
    assert_eq!(b["project_id"], "proj-1");
    assert_eq!(b["model_id"], "ibm/granite-3-8b-instruct");
}

#[tokio::test]
async fn watsonx_embeddings_use_the_embeddings_endpoint() {
    let (mock, reg) = mock_reg();
    mock.route(Method::Post, "/identity/token", iam_ok());
    mock.push(MockResponse::json(200, json!({"model_id":"ibm/slate-125m-english-rtrvr-v2","results":[{"embedding":[0.1,0.2]}],"input_token_count":1})));
    let v = run(&reg, "WatsonxEmbeddingsComponent", "embeddings", inputs(vec![("api_key", secret("ibm-key")), ("url", "https://us-south.ml.cloud.ibm.com".into()), ("project_id", "p".into()), ("model_name", "ibm/slate-125m-english-rtrvr-v2".into()), ("truncate_input_tokens", FlowValue::Number(100.into()))])).await.unwrap();
    assert_eq!(embed(v, EmbedPurpose::Document).await, vec![vec![0.1, 0.2]]);
    let r = &mock.requests()[1];
    assert!(r.url.contains("/ml/v1/text/embeddings"), "{}", r.url);
    assert_eq!(body(r)["inputs"], json!(["hello"]));
}

#[tokio::test]
async fn bedrock_converse_posts_to_the_converse_route_with_fields() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"output":{"message":{"role":"assistant","content":[{"text":"converse hi"}]}},"stopReason":"end_turn","usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}})));
    let v = run(
        &reg,
        "AmazonBedrockConverseModel",
        "text_output",
        inputs(vec![
            ("model_id", "anthropic.claude-3-5-sonnet-20241022-v2:0".into()),
            ("aws_access_key_id", secret("AKIAEXAMPLE")),
            ("aws_secret_access_key", secret("sekret")),
            ("region_name", "us-west-2".into()),
            ("top_k", FlowValue::Number(40.into())),
            ("max_tokens", FlowValue::Number(4096.into())),
            ("additional_model_fields", FlowValue::Json(json!([{"foo": "bar"}]))),
            ("input_value", "hi".into()),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(v.to_text().unwrap(), "converse hi");
    let r = &mock.requests()[0];
    assert!(r.url.starts_with("https://bedrock-runtime.us-west-2.amazonaws.com/model/"), "{}", r.url);
    assert!(r.url.ends_with("/converse"), "{}", r.url);
    let b = body(r);
    assert_eq!(b["additionalModelRequestFields"]["foo"], "bar");
    assert_eq!(b["additionalModelRequestFields"]["top_k"], 40);
    assert_eq!(b["inferenceConfig"]["maxTokens"], 4096);
    assert!(r.header_value("authorization").unwrap().starts_with("AWS4-HMAC-SHA256"));
}

fn data_rows(texts: &[&str]) -> FlowValue {
    FlowValue::List(texts.iter().map(|t| FlowValue::Data(Data::from_text(*t))).collect())
}

#[tokio::test]
async fn cohere_rerank_orders_and_scores_the_documents() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"id":"x","results":[{"index":2,"relevance_score":0.9},{"index":0,"relevance_score":0.1}]})));
    let v = run(&reg, "CohereRerank", "reranked_documents", inputs(vec![("api_key", secret("co-key")), ("search_query", "q".into()), ("search_results", data_rows(&["a", "b", "c"])), ("top_n", FlowValue::Number(2.into()))])).await.unwrap();
    let FlowValue::List(l) = v else { panic!() };
    let texts: Vec<String> = l.iter().map(|x| x.to_text().unwrap()).collect();
    assert_eq!(texts, ["c", "a"]);
    let FlowValue::Data(d) = &l[0] else { panic!() };
    assert!(d.data["relevance_score"].as_f64().unwrap() > 0.89);
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://api.cohere.com/v2/rerank");
    assert_eq!(r.header_value("authorization"), Some("Bearer co-key"));
    let b = body(r);
    assert_eq!(b["model"], "rerank-english-v3.0");
    assert_eq!(b["documents"], json!(["a", "b", "c"]));
    assert_eq!(b["top_n"], 2);
}

#[tokio::test]
async fn nvidia_rerank_posts_query_and_passages() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"rankings":[{"index":1,"logit":4.2},{"index":0,"logit":-1.0}]})));
    let v = run(&reg, "NvidiaRerankComponent", "reranked_documents", inputs(vec![("api_key", secret("nv-key")), ("search_query", "q".into()), ("search_results", data_rows(&["a", "b"]))])).await.unwrap();
    let FlowValue::List(l) = v else { panic!() };
    assert_eq!(l[0].to_text().unwrap(), "b");
    let r = &mock.requests()[0];
    assert!(r.url.starts_with("https://ai.api.nvidia.com/v1/retrieval/"), "{}", r.url);
    assert_eq!(r.header_value("authorization"), Some("Bearer nv-key"));
    let b = body(r);
    assert_eq!(b["query"], json!({"text": "q"}));
    assert_eq!(b["passages"], json!([{"text": "a"}, {"text": "b"}]));
}

#[tokio::test]
async fn rerank_with_nothing_to_rank_returns_an_empty_list() {
    let (mock, reg) = mock_reg();
    let v = run(&reg, "CohereRerank", "reranked_documents", inputs(vec![("api_key", secret("k")), ("search_query", "q".into())])).await.unwrap();
    assert!(matches!(v, FlowValue::List(l) if l.is_empty()));
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn fake_embeddings_have_the_requested_dimensions() {
    let (_m, reg) = mock_reg();
    let v = run(&reg, "LangChainFakeEmbeddings", "embeddings", inputs(vec![("dimensions", FlowValue::Number(7.into()))])).await.unwrap();
    assert_eq!(embed(v, EmbedPurpose::Document).await[0].len(), 7);
    let v = run(&reg, "LangChainFakeEmbeddings", "embeddings", inputs(vec![])).await.unwrap();
    assert_eq!(embed(v, EmbedPurpose::Query).await[0].len(), 5);
}

#[tokio::test]
async fn text_embedder_and_similarity_round_trip() {
    let (_m, reg) = mock_reg();
    let model = run(&reg, "LangChainFakeEmbeddings", "embeddings", inputs(vec![("dimensions", FlowValue::Number(4.into()))])).await.unwrap();
    let a = run(&reg, "TextEmbedderComponent", "embeddings", inputs(vec![("embedding_model", model.clone()), ("message", "alpha".into())])).await.unwrap();
    let FlowValue::Data(da) = &a else { panic!() };
    assert_eq!(da.data["text"], "alpha");
    assert_eq!(da.data["embeddings"].as_array().unwrap().len(), 4);
    let bad = run(&reg, "TextEmbedderComponent", "embeddings", inputs(vec![("embedding_model", model.clone()), ("message", "".into())])).await.unwrap();
    let FlowValue::Data(db) = &bad else { panic!() };
    assert_eq!(db.data["error"], "No text content found in message");
    for (metric, key) in [("Cosine Similarity", "cosine_similarity"), ("Euclidean Distance", "euclidean_distance"), ("Manhattan Distance", "manhattan_distance")] {
        let v = run(&reg, "EmbeddingSimilarityComponent", "similarity_data", inputs(vec![("embedding_vectors", FlowValue::List(vec![a.clone(), a.clone()])), ("similarity_metric", metric.into())])).await.unwrap();
        let FlowValue::Data(d) = v else { panic!() };
        let s = d.data["similarity_score"][key].as_f64().unwrap();
        assert!(if key == "cosine_similarity" { (s - 1.0).abs() < 1e-6 } else { s.abs() < 1e-9 }, "{key} {s}");
    }
    let one = run(&reg, "EmbeddingSimilarityComponent", "similarity_data", inputs(vec![("embedding_vectors", FlowValue::List(vec![a.clone()]))])).await;
    assert!(one.is_err());
}

#[tokio::test]
async fn hugging_face_tei_posts_to_the_embed_route() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!([[0.3, 0.4]])));
    let v = run(&reg, "HuggingFaceInferenceAPIEmbeddings", "embeddings", inputs(vec![("inference_endpoint", "http://tei.example:8080".into()), ("model_name", "BAAI/bge-large-en-v1.5".into()), ("api_key", secret("hf-key"))])).await.unwrap();
    assert_eq!(embed(v, EmbedPurpose::Document).await, vec![vec![0.3, 0.4]]);
    let r = &mock.requests()[0];
    assert_eq!(r.url, "http://tei.example:8080/embed");
    assert_eq!(r.header_value("authorization"), Some("Bearer hf-key"));
    assert_eq!(body(r)["inputs"], json!(["hello"]));
}

fn fake_chat_model() -> FlowValue {
    let opts = BuiltinOptions::default();
    FlowValue::Model(opts.models.init_chat_model("fake:gpt-4o", &nexura_llm::ProviderOptions::new()).unwrap())
}

#[tokio::test]
async fn not_diamond_routes_through_modelselect_then_calls_the_chosen_model() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"providers":[{"provider":"openai","model":"gpt-4o"}],"session_id":"s"})));
    let m = fake_chat_model();
    let v = run(&reg, "NotDiamond", "output", inputs(vec![("api_key", secret("nd-key")), ("input_value", "hello".into()), ("system_message", "be brief".into()), ("models", FlowValue::List(vec![m.clone()])), ("tradeoff", "cost".into()), ("preference_id", "pref-1".into())])).await.unwrap();
    assert!(!v.to_text().unwrap().is_empty());
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://api.notdiamond.ai/v2/modelRouter/modelSelect");
    assert_eq!(r.header_value("authorization"), Some("Bearer nd-key"));
    let b = body(r);
    assert_eq!(b["llm_providers"], json!([{"provider":"openai","model":"gpt-4o"}]));
    assert_eq!(b["messages"][0], json!({"role":"system","content":"be brief"}));
    assert_eq!(b["messages"][1], json!({"role":"user","content":"hello"}));
    assert_eq!(b["tradeoff"], "cost");
    assert_eq!(b["preference_id"], "pref-1");
    assert_eq!(b["hash_content"], false);
    // no scripted reply left: the router call fails and the first model is the fallback
    let sel = run(&reg, "NotDiamond", "selected_model", inputs(vec![("api_key", secret("nd-key")), ("input_value", "hello".into()), ("models", FlowValue::List(vec![m]))])).await.unwrap();
    assert!(!sel.to_text().unwrap().is_empty());
}

#[tokio::test]
async fn twelvelabs_text_embeddings_post_multipart_with_the_api_key_header() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"model_name":"Marengo-retrieval-2.7","text_embedding":{"segments":[{"float":[0.1,0.2,0.3]},{"float":[9.0]}]}})));
    let v = run(&reg, "TwelveLabsTextEmbeddings", "embeddings", inputs(vec![("api_key", secret("tl-key"))])).await.unwrap();
    assert_eq!(embed(v, EmbedPurpose::Query).await, vec![vec![0.1, 0.2, 0.3]]);
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://api.twelvelabs.io/v1.3/embed");
    assert_eq!(r.header_value("x-api-key"), Some("tl-key"));
    assert!(r.header_value("content-type").unwrap().starts_with("multipart/form-data; boundary="));
    let text = String::from_utf8_lossy(r.body.as_ref().unwrap()).into_owned();
    assert!(text.contains("name=\"model_name\"\r\n\r\nMarengo-retrieval-2.7"));
    assert!(text.contains("name=\"text\"\r\n\r\nhello"));
}

#[tokio::test]
async fn twelvelabs_video_embeddings_create_poll_and_pick_the_video_scope() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"_id":"task-9"})));
    mock.push(MockResponse::json(200, json!({"_id":"task-9","status":"ready"})));
    mock.push(MockResponse::json(200, json!({"_id":"task-9","status":"ready","video_embedding":{"segments":[{"float":[1.0],"embedding_scope":"clip"},{"float":[0.7,0.8],"embedding_scope":"video"}]}})));
    let v = run(&reg, "TwelveLabsVideoEmbeddings", "embeddings", inputs(vec![("api_key", secret("tl-key"))])).await.unwrap();
    let FlowValue::Embeddings(e) = v else { panic!() };
    let out = e.embed(&["https://example.com/v.mp4".to_owned()], EmbedPurpose::Document, &ExecutionContext::new()).await.unwrap();
    assert_eq!(out.vectors, vec![vec![0.7, 0.8]]);
    let reqs = mock.requests();
    assert_eq!(reqs[0].url, "https://api.twelvelabs.io/v1.3/embed/tasks");
    let text = String::from_utf8_lossy(reqs[0].body.as_ref().unwrap()).into_owned();
    assert!(text.contains("name=\"video_url\"\r\n\r\nhttps://example.com/v.mp4"));
    assert_eq!(text.matches("name=\"video_embedding_scope\"").count(), 2);
    assert_eq!(reqs[1].url, "https://api.twelvelabs.io/v1.3/embed/tasks/task-9/status");
    assert_eq!(reqs[2].url, "https://api.twelvelabs.io/v1.3/embed/tasks/task-9");
    assert_eq!(reqs[2].header_value("x-api-key"), Some("tl-key"));
}

#[tokio::test]
async fn twelvelabs_video_task_failure_is_reported() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"_id":"t"})));
    mock.push(MockResponse::json(200, json!({"status":"failed"})));
    let v = run(&reg, "TwelveLabsVideoEmbeddings", "embeddings", inputs(vec![("api_key", secret("tl-key"))])).await.unwrap();
    let FlowValue::Embeddings(e) = v else { panic!() };
    let err = e.embed(&["https://example.com/v.mp4".to_owned()], EmbedPurpose::Document, &ExecutionContext::new()).await.err().unwrap().to_string();
    assert!(err.contains("failed"), "{err}");
}


#[tokio::test]
async fn image_files_of_the_input_message_reach_the_provider_as_image_parts() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pic.png"), b"\x89PNG\r\n\x1a\nPIXELS").unwrap();
    std::fs::write(dir.path().join("note.txt"), b"not an image").unwrap();
    let mock = MockTransport::new();
    mock.push(chat_ok("a picture"));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()).with_file_root(dir.path()));
    let mut msg = weftra_core::value::LfMessage::new("what is this?");
    msg.files = vec![json!("pic.png"), json!("note.txt"), json!("https://example.com/remote.jpg"), json!("missing.png")];
    let v = run(&reg, "OpenAIModel", "text_output", inputs(vec![("api_key", secret("k")), ("input_value", FlowValue::Message(msg))])).await.unwrap();
    assert_eq!(v.to_text().unwrap(), "a picture");
    let b = body(&mock.requests()[0]);
    let content = b["messages"][0]["content"].as_array().unwrap_or_else(|| panic!("multi-part content expected: {b}"));
    let urls: Vec<String> = content.iter().filter(|p| p["type"] == "image_url").map(|p| p["image_url"]["url"].as_str().unwrap().to_owned()).collect();
    assert_eq!(urls.len(), 2, "{b}");
    assert!(urls[0].starts_with("data:image/png;base64,"));
    assert_eq!(urls[1], "https://example.com/remote.jpg");
    assert!(content.iter().any(|p| p["type"] == "text" && p["text"] == "what is this?"));
}

#[tokio::test]
async fn language_model_component_offers_the_catalog_providers() {
    let (mock, reg) = mock_reg();
    mock.push(chat_ok("from sambanova"));
    let n = reg.frontend_node("LanguageModelComponent").unwrap();
    let opts = n.field("provider").unwrap().options.get().unwrap().as_array().unwrap().iter().filter_map(|v| v.as_str()).map(str::to_owned).collect::<Vec<_>>();
    for l in ["AI/ML API", "CometAPI", "EmpirioLabs AI", "MariTalk", "Novita AI", "SambaNova"] {
        assert!(opts.iter().any(|o| o == l), "{l} missing from {opts:?}");
    }
    let v = run(&reg, "LanguageModelComponent", "text_output", inputs(vec![("model", FlowValue::Json(json!([{"name": "Meta-Llama-3.3-70B-Instruct", "provider": "SambaNova"}]))), ("api_key", secret("sn-key")), ("input_value", "hi".into())])).await.unwrap();
    assert_eq!(v.to_text().unwrap(), "from sambanova");
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://api.sambanova.ai/v1/chat/completions");
    assert_eq!(r.header_value("authorization"), Some("Bearer sn-key"));
}


#[tokio::test]
async fn nvidia_detailed_thinking_prepends_the_nim_system_message() {
    let (mock, reg) = mock_reg();
    mock.push(chat_ok("thought"));
    mock.push(chat_ok("plain"));
    let base = |extra: Vec<(&'static str, FlowValue)>| {
        let mut v = vec![("api_key", secret("nv-key")), ("model_name", "nvidia/nemotron".into()), ("input_value", "hi".into())];
        v.extend(extra);
        inputs(v)
    };
    run(&reg, "NVIDIAModelComponent", "text_output", base(vec![("detailed_thinking", FlowValue::Bool(true))])).await.unwrap();
    run(&reg, "NVIDIAModelComponent", "text_output", base(vec![])).await.unwrap();
    let reqs = mock.requests();
    assert_eq!(body(&reqs[0])["messages"][0], json!({"role": "system", "content": "detailed thinking on"}));
    assert_eq!(body(&reqs[1])["messages"][0]["role"], "user");
}

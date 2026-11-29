//! Template shape tests of slice (b): type keys, field names, kinds, outputs (Langflow names).

use weftra_core::wire::FrontendNode;
use serde_json::json;

use crate::*;

fn node(ty: &str) -> FrontendNode {
    builtin_registry(BuiltinOptions::default()).frontend_node(ty).unwrap_or_else(|| panic!("{ty} not registered"))
}

fn outs(n: &FrontendNode) -> Vec<(String, Vec<String>)> {
    n.outputs().iter().map(|o| (o.name_str().to_owned(), o.types_slice().to_vec())).collect()
}

fn kind(n: &FrontendNode, f: &str, input_type: &str) {
    assert_eq!(n.field(f).unwrap_or_else(|| panic!("missing field {f}")).input_type.as_str(), Some(input_type), "{f}");
}

fn secret(n: &FrontendNode, f: &str) {
    assert!(n.field(f).unwrap_or_else(|| panic!("missing field {f}")).is_secret(), "{f} secret");
}

fn model_outputs(n: &FrontendNode) {
    assert_eq!(outs(n), vec![("text_output".to_owned(), vec!["Message".to_owned()]), ("model_output".to_owned(), vec!["LanguageModel".to_owned()])]);
    assert_eq!(n.outputs()[0].method_str(), "text_response");
    assert_eq!(n.outputs()[1].method_str(), "build_model");
    kind(n, "input_value", "MessageInput");
    kind(n, "system_message", "MultilineInput");
    kind(n, "stream", "BoolInput");
}

fn embeddings_out(n: &FrontendNode) {
    assert_eq!(outs(n), vec![("embeddings".to_owned(), vec!["Embeddings".to_owned()])]);
    assert_eq!(n.outputs()[0].method_str(), "build_embeddings");
}

#[test]
fn compat_chat_templates() {
    for (ty, display, fields) in [
        ("AIMLModel", "AI/ML API", &["max_tokens", "model_kwargs", "model_name", "aiml_api_base", "api_key", "temperature"][..]),
        ("CometAPIModel", "CometAPI", &["api_key", "app_name", "model_name", "model_kwargs", "temperature", "max_tokens", "seed", "json_mode"][..]),
        ("EmpirioLabsModel", "EmpirioLabs AI", &["max_tokens", "model_kwargs", "json_mode", "model_name", "api_key", "temperature", "seed", "output_parser"][..]),
        ("Maritalk", "MariTalk", &["max_tokens", "model_name", "api_key", "temperature"][..]),
        ("NovitaModel", "Novita AI", &["max_tokens", "model_kwargs", "json_mode", "model_name", "api_key", "temperature", "seed", "output_parser"][..]),
        ("SambaNovaModel", "SambaNova", &["base_url", "model_name", "api_key", "max_tokens", "top_p", "temperature"][..]),
        ("LMStudioModel", "LM Studio", &["max_tokens", "model_kwargs", "model_name", "base_url", "api_key", "temperature", "seed"][..]),
        ("LiteLLMProxyModel", "LiteLLM Proxy", &["api_base", "api_key", "model_name", "temperature", "max_tokens", "timeout", "max_retries"][..]),
        ("BaiduQianfanChatModel", "Qianfan", &["model", "qianfan_ak", "qianfan_sk", "top_p", "temperature", "penalty_score", "endpoint"][..]),
        ("OrcaRouterComponent", "OrcaRouter", &["api_key", "model_name", "temperature", "max_tokens"][..]),
        ("IBMwatsonxModel", "IBM watsonx.ai", &["base_url", "project_id", "space_id", "api_key", "model_name", "max_tokens", "stop_sequence", "temperature", "top_p", "frequency_penalty", "presence_penalty", "seed", "logprobs", "top_logprobs", "logit_bias"][..]),
        ("AmazonBedrockConverseModel", "Amazon Bedrock Converse", &["model_id", "aws_access_key_id", "aws_secret_access_key", "aws_session_token", "credentials_profile_name", "region_name", "endpoint_url", "temperature", "max_tokens", "top_p", "top_k", "disable_streaming", "additional_model_fields"][..]),
    ] {
        let n = node(ty);
        assert_eq!(n.display_name.as_str(), Some(display), "{ty}");
        model_outputs(&n);
        for f in fields {
            assert!(n.field(f).is_some(), "{ty} lacks field {f}");
        }
    }
    let n = node("AIMLModel");
    secret(&n, "api_key");
    kind(&n, "model_name", "DropdownInput");
    kind(&n, "temperature", "SliderInput");
    kind(&n, "model_kwargs", "DictInput");
    assert_eq!(n.field("api_key").unwrap().value, json!("AIML_API_KEY").into());
    kind(&node("NovitaModel"), "output_parser", "HandleInput");
    secret(&node("BaiduQianfanChatModel"), "qianfan_ak");
    secret(&node("BaiduQianfanChatModel"), "qianfan_sk");
    kind(&node("Maritalk"), "temperature", "FloatInput");
    assert!(node("AmazonBedrockConverseModel").field("additional_model_fields").unwrap().is_list_field());
}

#[test]
fn embedding_templates() {
    for (ty, fields) in [
        ("AIMLEmbeddings", &["model_name", "aiml_api_key"][..]),
        ("CloudflareWorkersAIEmbeddings", &["account_id", "api_token", "model_name", "strip_new_lines", "batch_size", "api_base_url", "headers"][..]),
        ("LMStudioEmbeddingsComponent", &["model", "base_url", "api_key", "temperature"][..]),
        ("MistalAIEmbeddings", &["model", "mistral_api_key", "max_concurrent_requests", "max_retries", "timeout", "endpoint"][..]),
        ("WatsonxEmbeddingsComponent", &["url", "project_id", "space_id", "api_key", "model_name", "truncate_input_tokens", "input_text"][..]),
        ("LangChainFakeEmbeddings", &["dimensions"][..]),
        ("HuggingFaceInferenceAPIEmbeddings", &["api_key", "inference_endpoint", "model_name"][..]),
        ("TwelveLabsTextEmbeddings", &["api_key", "model", "max_retries", "request_timeout"][..]),
        ("TwelveLabsVideoEmbeddings", &["api_key", "model_name", "request_timeout"][..]),
    ] {
        let n = node(ty);
        embeddings_out(&n);
        for f in fields {
            assert!(n.field(f).is_some(), "{ty} lacks field {f}");
        }
    }
    secret(&node("CloudflareWorkersAIEmbeddings"), "api_token");
    secret(&node("MistalAIEmbeddings"), "mistral_api_key");
    kind(&node("CloudflareWorkersAIEmbeddings"), "headers", "DictInput");
    assert_eq!(node("LangChainFakeEmbeddings").field("dimensions").unwrap().value, json!(5).into());
}

#[test]
fn utility_rerank_and_router_templates() {
    for ty in ["CohereRerank", "NvidiaRerankComponent"] {
        let n = node(ty);
        assert_eq!(outs(&n), vec![("reranked_documents".to_owned(), vec!["Data".to_owned(), "JSON".to_owned()])]);
        assert_eq!(n.outputs()[0].method_str(), "compress_documents");
        kind(&n, "search_query", "MultilineInput");
        assert!(n.field("search_query").unwrap().tool_mode.is_true());
        kind(&n, "search_results", "DataInput");
        assert!(n.field("search_results").unwrap().is_list_field());
        kind(&n, "top_n", "IntInput");
        assert_eq!(n.field("top_n").unwrap().value, json!(3).into());
        secret(&n, "api_key");
    }
    assert!(node("NvidiaRerankComponent").field("base_url").is_some());
    let n = node("TextEmbedderComponent");
    kind(&n, "embedding_model", "HandleInput");
    assert_eq!(n.field("embedding_model").unwrap().input_types_slice(), ["Embeddings"]);
    assert_eq!(outs(&n)[0].0, "embeddings");
    let n = node("EmbeddingSimilarityComponent");
    kind(&n, "embedding_vectors", "DataInput");
    assert_eq!(outs(&n)[0].0, "similarity_data");
    let n = node("NotDiamond");
    kind(&n, "models", "HandleInput");
    assert!(n.field("models").unwrap().is_list_field());
    secret(&n, "api_key");
    assert_eq!(outs(&n)[0], ("output".to_owned(), vec!["Message".to_owned()]));
    assert_eq!(outs(&n)[1].0, "selected_model");
    assert_eq!(n.outputs()[1].method_str(), "get_selected_model");
}

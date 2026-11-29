//! AstraDB component: embedding-model picker, hybrid search + reranker input, score threshold, metadata filter and
//! `deletion_field`, against a scripted Data API transport.

use indexmap::IndexMap;
use nexura_core::http::{Method, MockResponse, MockTransport};
use weftra_core::value::{Data, LfMessage};
use weftra_core::{ComponentContext, ComponentError, FlowValue};
use serde_json::json;

use crate::astra_search::search_filter;
use crate::*;

const COLL_URL: &str = "https://db-1.apps.astra.datastax.com/api/json/v1/ks/docs";

fn run_inputs(extra: Vec<(&str, FlowValue)>) -> IndexMap<String, FlowValue> {
    let mut m: IndexMap<String, FlowValue> = IndexMap::new();
    for (k, v) in [
        ("api_endpoint", "https://db-1.apps.astra.datastax.com/".into()),
        ("token", "AstraCS:sekrit".into()),
        ("keyspace", "ks".into()),
        ("collection_name", "docs".into()),
        ("embedding_model", FlowValue::Json(json!([{"name": "e", "provider": "fake"}]))),
    ] {
        m.insert(k.to_owned(), v);
    }
    for (k, v) in extra {
        m.insert(k.to_owned(), v);
    }
    m
}

fn registry(mock: &MockTransport) -> weftra_core::ComponentRegistry {
    builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()))
}

async fn search(mock: &MockTransport, extra: Vec<(&str, FlowValue)>) -> Result<FlowValue, ComponentError> {
    let ctx = ComponentContext::standalone("AstraDB-1", run_inputs(extra));
    registry(mock).get("AstraDB").unwrap().run_output("search_results", &ctx).await
}

fn texts(v: &FlowValue) -> Vec<String> {
    let FlowValue::List(l) = v else { panic!("list expected: {v:?}") };
    l.iter().map(|x| x.to_text().unwrap()).collect()
}

fn collections() -> MockResponse {
    MockResponse::json(200, json!({"status": {"collections": [{"name": "docs", "options": {"vector": {"dimension": 128, "metric": "cosine"}}}]}}))
}

#[test]
fn template_has_the_langflow_inputs() {
    let reg = builtin_registry(BuiltinOptions::default());
    let t = reg.get("AstraDB").unwrap().template();
    let names: Vec<&str> = t.inputs.iter().map(|i| i.name.as_str()).collect();
    for n in ["embedding_model", "api_key", "search_method", "reranker", "lexical_terms", "search_score_threshold", "advanced_search_filter", "deletion_field", "content_field", "environment", "database_name", "autodetect_collection"] {
        assert!(names.contains(&n), "missing {n}: {names:?}");
    }
    let em = t.inputs.iter().find(|i| i.name == "embedding_model").unwrap();
    assert!(!em.required, "the embedding model is optional (Astra Vectorize collections need none)");
    let sm = t.inputs.iter().find(|i| i.name == "search_method").unwrap();
    assert_eq!(sm.value, Some(json!("Vector Search")));
}

#[tokio::test]
async fn hybrid_search_sends_find_and_rerank_with_vector_lexical_terms_and_filter() {
    let mock = MockTransport::new();
    mock.route_always(
        Method::Post,
        COLL_URL,
        MockResponse::json(200, json!({"data": {"documents": [{"_id": "1", "text": "hybrid one", "metadata": {"lang": "en"}}, {"_id": "2", "text": "hybrid two", "metadata": {}}]}, "status": {"documentResponses": []}})),
    );
    let v = search(
        &mock,
        vec![
            ("search_method", "Hybrid Search".into()),
            ("search_query", FlowValue::Message(LfMessage::new("what is hybrid"))),
            ("lexical_terms", "hybrid rerank".into()),
            ("reranker", "nvidia/llama-3.2-nv-rerankqa-1b-v2".into()),
            ("number_of_results", FlowValue::Number(2.into())),
            ("advanced_search_filter", FlowValue::Json(json!({"lang": "en"}))),
        ],
    )
    .await
    .unwrap();
    assert_eq!(texts(&v), vec!["hybrid one", "hybrid two"]);
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1, "hybrid search is one findAndRerank call");
    assert_eq!(reqs[0].header_value("token"), Some("AstraCS:sekrit"));
    let body = reqs[0].json_body().unwrap();
    let far = &body["findAndRerank"];
    assert_eq!(far["sort"]["$hybrid"]["$lexical"], "hybrid rerank");
    assert!(far["sort"]["$hybrid"]["$vector"].as_array().is_some_and(|a| !a.is_empty()));
    assert_eq!(far["rerankQuery"], "what is hybrid");
    assert_eq!(far["options"]["limit"], 2);
    assert_eq!(far["options"]["includeScores"], true);
    assert_eq!(far["filter"], json!({"metadata.lang": {"$eq": "en"}}));
}

#[tokio::test]
async fn hybrid_search_uses_the_query_as_lexical_terms_when_none_are_given() {
    let mock = MockTransport::new();
    mock.route_always(Method::Post, COLL_URL, MockResponse::json(200, json!({"data": {"documents": []}})));
    let v = search(&mock, vec![("search_method", "Hybrid Search".into()), ("search_query", "plain query".into())]).await.unwrap();
    assert!(texts(&v).is_empty());
    assert_eq!(mock.requests()[0].json_body().unwrap()["findAndRerank"]["sort"]["$hybrid"]["$lexical"], "plain query");
}

#[tokio::test]
async fn hybrid_errors_never_leak_the_token() {
    let mock = MockTransport::new();
    mock.route_always(Method::Post, COLL_URL, MockResponse::json(200, json!({"errors": [{"errorCode": "X", "message": "bad AstraCS:sekrit request"}]})));
    let e = search(&mock, vec![("search_method", "Hybrid Search".into()), ("search_query", "q".into())]).await.err().unwrap().to_string();
    assert!(e.contains("Astra DB") && !e.contains("sekrit"), "{e}");
}

#[tokio::test]
async fn an_embedding_model_is_needed_without_an_embeddings_handle() {
    let mock = MockTransport::new();
    let mut inputs = run_inputs(vec![("search_query", "q".into())]);
    inputs.shift_remove("embedding_model");
    let ctx = ComponentContext::standalone("AstraDB-1", inputs);
    let e = registry(&mock).get("AstraDB").unwrap().run_output("search_results", &ctx).await.err().unwrap().to_string();
    assert!(e.contains("embedding model"), "{e}");
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn vector_search_applies_the_score_threshold() {
    let hit = |id: &str, sim: f64| json!({"_id": id, "text": format!("text {id}"), "metadata": {}, "$similarity": sim});
    let scripted = || {
        let m = MockTransport::new();
        m.push(collections());
        m.push(MockResponse::json(200, json!({"data": {"documents": [hit("a", 0.99), hit("b", 0.6)]}})));
        m
    };
    let all = search(&scripted(), vec![("search_query", "q".into())]).await.unwrap();
    assert_eq!(texts(&all).len(), 2);
    let thr = FlowValue::Number(serde_json::Number::from_f64(0.9).unwrap());
    let kept = search(&scripted(), vec![("search_query", "q".into()), ("search_type", "Similarity with score threshold".into()), ("search_score_threshold", thr)]).await.unwrap();
    assert_eq!(texts(&kept), vec!["text a"]);
}

#[tokio::test]
async fn deletion_field_deletes_matching_documents_before_ingest() {
    let mock = MockTransport::new();
    mock.route(Method::Post, COLL_URL, MockResponse::json(200, json!({"status": {"deletedCount": 2}})));
    for _ in 0..3 {
        mock.push(collections());
    }
    mock.push(MockResponse::json(200, json!({"status": {"ok": 1}})));
    let mut d = Data::from_text("body");
    d.data.insert("source".into(), json!("a.md"));
    let ctx = ComponentContext::standalone("AstraDB-1", run_inputs(vec![("ingest_data", FlowValue::List(vec![FlowValue::Data(d)])), ("deletion_field", "source".into())]));
    let _ = registry(&mock).get("AstraDB").unwrap().run_output("vector_store", &ctx).await;
    let del = mock.requests().into_iter().filter_map(|r| r.json_body()).find(|b| b.get("deleteMany").is_some()).expect("a deleteMany request");
    assert_eq!(del, json!({"deleteMany": {"filter": {"metadata.source": {"$in": ["a.md"]}}}}));
}

#[test]
fn search_filter_maps_scalars_and_arrays() {
    let ctx = ComponentContext::standalone("A", [("advanced_search_filter".to_owned(), FlowValue::Json(json!({"a": 1, "b": ["x", "y"]})))].into_iter().collect());
    let f = search_filter(&ctx).unwrap().unwrap();
    let astra = nexura_astra::to_astra_filter(&f).unwrap().unwrap();
    assert_eq!(astra, json!({"$and": [{"metadata.a": {"$eq": 1}}, {"metadata.b": {"$in": ["x", "y"]}}]}));
    assert!(search_filter(&ComponentContext::standalone("A", IndexMap::new())).unwrap().is_none());
}

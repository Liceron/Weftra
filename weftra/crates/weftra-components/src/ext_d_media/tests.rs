//! Behaviour tests of the media components: exact requests on `MockTransport`, answers mapped to Langflow shapes.

use indexmap::IndexMap;
use nexura_core::http::{HttpRequest, Method, MockResponse, MockTransport};
use weftra_core::value::{Data, Secret};
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, FlowValue};
use serde_json::{json, Value};

use crate::*;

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

fn body(r: &HttpRequest) -> Value {
    r.json_body().unwrap_or_else(|| panic!("no json body on {}", r.url))
}

fn data(v: &FlowValue) -> Data {
    let FlowValue::Data(d) = v else { panic!("data expected, got {v:?}") };
    d.clone()
}

fn data_of(pairs: Value) -> FlowValue {
    FlowValue::Data(Data::from_map(pairs.as_object().unwrap().clone()))
}

// ---- AssemblyAI ------------------------------------------------------------------------------

#[tokio::test]
async fn assemblyai_start_uploads_the_file_then_creates_the_transcript() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.mp3"), b"AUDIO").unwrap();
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"upload_url": "https://cdn.assemblyai.com/upload/x"})));
    mock.push(MockResponse::json(200, json!({"id": "tr-1", "status": "queued", "error": null})));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()).with_file_root(dir.path()));
    let v = run(&reg, "AssemblyAITranscriptionJobCreator", "transcript_id", inputs(vec![("api_key", secret("aai-key")), ("audio_file", "a.mp3".into()), ("speaker_labels", FlowValue::Bool(true)), ("speakers_expected", "2".into()), ("language_code", "en".into())])).await.unwrap();
    assert_eq!(data(&v).data["transcript_id"], "tr-1");
    let reqs = mock.requests();
    assert_eq!(reqs[0].url, "https://api.assemblyai.com/v2/upload");
    assert_eq!(reqs[0].header_value("authorization"), Some("aai-key"));
    assert_eq!(reqs[0].header_value("content-type"), Some("application/octet-stream"));
    assert_eq!(reqs[0].body.as_ref().unwrap().as_ref(), b"AUDIO");
    assert_eq!(reqs[1].url, "https://api.assemblyai.com/v2/transcript");
    let b = body(&reqs[1]);
    assert_eq!(b["audio_url"], "https://cdn.assemblyai.com/upload/x");
    assert_eq!(b["speaker_labels"], true);
    assert_eq!(b["speakers_expected"], 2);
    assert_eq!(b["language_code"], "en");
    assert_eq!(b["speech_model"], "best");
}

#[tokio::test]
async fn assemblyai_start_reports_input_errors_as_data() {
    let (mock, reg) = mock_reg();
    let v = run(&reg, "AssemblyAITranscriptionJobCreator", "transcript_id", inputs(vec![("api_key", secret("k"))])).await.unwrap();
    assert_eq!(data(&v).data["error"], "Error: Either an audio file or an audio URL must be specified");
    let v = run(&reg, "AssemblyAITranscriptionJobCreator", "transcript_id", inputs(vec![("api_key", secret("k")), ("audio_file_url", "https://x/a.mp3".into()), ("speakers_expected", "two".into())])).await.unwrap();
    assert_eq!(data(&v).data["error"], "Error: Expected Number of Speakers must be a valid integer");
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn assemblyai_poll_waits_for_completion_and_orders_the_fields() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"id": "tr-1", "status": "processing"})));
    mock.push(MockResponse::json(200, json!({"id": "tr-1", "status": "completed", "text": "hello world", "utterances": [{"speaker": "A", "text": "hello"}], "confidence": 0.9})));
    let v = run(&reg, "AssemblyAITranscriptionJobPoller", "transcription_result", inputs(vec![("api_key", secret("aai-key")), ("transcript_id", data_of(json!({"transcript_id": "tr-1"}))), ("polling_interval", FlowValue::Number(serde_json::Number::from_f64(0.0).unwrap()))])).await.unwrap();
    let d = data(&v);
    assert_eq!(d.data.keys().take(3).collect::<Vec<_>>(), ["text", "utterances", "id"]);
    assert_eq!(d.data["text"], "hello world");
    assert_eq!(mock.requests().len(), 2);
    assert_eq!(mock.requests()[0].url, "https://api.assemblyai.com/v2/transcript/tr-1");
    // an error from the previous step is passed through without a request
    let before = mock.requests().len();
    let v = run(&reg, "AssemblyAITranscriptionJobPoller", "transcription_result", inputs(vec![("api_key", secret("k")), ("transcript_id", data_of(json!({"error": "boom"})))])).await.unwrap();
    assert_eq!(data(&v).data["error"], "boom");
    assert_eq!(mock.requests().len(), before);
}

#[tokio::test]
async fn assemblyai_poll_turns_a_failed_transcript_into_error_data() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"id": "tr-2", "status": "error", "error": "bad audio"})));
    let v = run(&reg, "AssemblyAITranscriptionJobPoller", "transcription_result", inputs(vec![("api_key", secret("k")), ("transcript_id", data_of(json!({"transcript_id": "tr-2"})))])).await.unwrap();
    assert!(data(&v).data["error"].as_str().unwrap().contains("bad audio"));
}

#[tokio::test]
async fn assemblyai_subtitles_request_the_format_route() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::text(200, "1\n00:00:00,000 --> 00:00:01,000\nhi\n"));
    let v = run(&reg, "AssemblyAIGetSubtitles", "subtitles", inputs(vec![("api_key", secret("k")), ("transcription_result", data_of(json!({"id": "tr-1"}))), ("subtitle_format", "srt".into()), ("chars_per_caption", FlowValue::Number(32.into()))])).await.unwrap();
    let d = data(&v);
    assert_eq!(d.data["format"], "srt");
    assert!(d.data["subtitles"].as_str().unwrap().contains("00:00:00,000"));
    assert_eq!(mock.requests()[0].url, "https://api.assemblyai.com/v2/transcript/tr-1/srt?chars_per_caption=32");
}

#[tokio::test]
async fn assemblyai_lemur_posts_the_task() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"id": "tr-1", "status": "completed"})));
    mock.push(MockResponse::json(200, json!({"request_id": "r1", "response": "a summary", "usage": {"input_tokens": 5}})));
    let v = run(&reg, "AssemblyAILeMUR", "lemur_response", inputs(vec![("api_key", secret("k")), ("transcription_result", data_of(json!({"id": "tr-1"}))), ("prompt", "Summarize".into())])).await.unwrap();
    assert_eq!(data(&v).data["response"], "a summary");
    let r = &mock.requests()[1];
    assert_eq!(r.url, "https://api.assemblyai.com/lemur/v3/generate/task");
    let b = body(r);
    assert_eq!(b["transcript_ids"], json!(["tr-1"]));
    assert_eq!(b["prompt"], "Summarize");
    assert_eq!(b["final_model"], "claude3_5_sonnet");
    // question-answer without questions
    let v = run(&reg, "AssemblyAILeMUR", "lemur_response", inputs(vec![("api_key", secret("k")), ("transcript_ids", "a, b".into()), ("endpoint", "question-answer".into())])).await.unwrap();
    assert!(data(&v).data["error"].as_str().unwrap().contains("Questions"));
}

#[tokio::test]
async fn assemblyai_list_follows_prev_url_when_limit_is_zero() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"page_details": {"limit": 100, "result_count": 1, "current_url": "x", "prev_url": "https://api.assemblyai.com/v2/transcript?limit=100&before_id=b-1", "next_url": null}, "transcripts": [{"id": "t1", "status": "completed"}]})));
    mock.push(MockResponse::json(200, json!({"page_details": {"limit": 100, "result_count": 1, "current_url": "y", "prev_url": null, "next_url": "z"}, "transcripts": [{"id": "t2", "status": "error"}]})));
    let v = run(&reg, "AssemblyAIListTranscripts", "transcript_list", inputs(vec![("api_key", secret("k")), ("limit", FlowValue::Number(0.into())), ("status_filter", "all".into())])).await.unwrap();
    let FlowValue::List(l) = v else { panic!() };
    assert_eq!(l.len(), 2);
    let reqs = mock.requests();
    assert_eq!(reqs[0].url, "https://api.assemblyai.com/v2/transcript?limit=100");
    assert_eq!(reqs[1].url, "https://api.assemblyai.com/v2/transcript?limit=100&before_id=b-1");
    // single page with filters
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"page_details": {"limit": 5, "result_count": 0, "current_url": "x", "prev_url": null, "next_url": null}, "transcripts": []})));
    run(&reg, "AssemblyAIListTranscripts", "transcript_list", inputs(vec![("api_key", secret("k")), ("limit", FlowValue::Number(5.into())), ("status_filter", "completed".into()), ("created_on", "2026-01-02".into())])).await.unwrap();
    assert_eq!(mock.requests()[0].url, "https://api.assemblyai.com/v2/transcript?limit=5&status=completed&created_on=2026-01-02");
}

#[tokio::test]
async fn assemblyai_transcriber_returns_the_transcript_message_for_the_starter() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"id": "tr-9", "status": "queued"})));
    mock.push(MockResponse::json(200, json!({"id": "tr-9", "status": "completed", "text": "plain text", "utterances": [{"speaker": "A", "text": "hi"}, {"speaker": "B", "text": "yo"}]})));
    let v = run(&reg, "AssemblyAITranscriber", "transcript", inputs(vec![("api_key", secret("k")), ("audio_url", "https://assembly.ai/wildfires.mp3".into()), ("speaker_labels", FlowValue::Bool(true))])).await.unwrap();
    assert_eq!(v.to_text().unwrap(), "Speaker A: hi\nSpeaker B: yo");
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://api.assemblyai.com/v2/transcript");
    assert_eq!(body(r)["audio_url"], "https://assembly.ai/wildfires.mp3");
    assert_eq!(body(r)["speaker_labels"], true);
    assert_eq!(mock.requests()[1].method, Method::Get);
}

#[tokio::test]
async fn assemblyai_errors_never_echo_the_key() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::text(401, "invalid key aai-SECRET"));
    let v = run(&reg, "AssemblyAITranscriptionJobCreator", "transcript_id", inputs(vec![("api_key", secret("aai-SECRET")), ("audio_file_url", "https://x/a.mp3".into())])).await.unwrap();
    assert!(!data(&v).data["error"].as_str().unwrap().contains("SECRET"));
}

// ---- JigsawStack -----------------------------------------------------------------------------

async fn jigsaw(ty: &str, output: &str, extra: Vec<(&str, FlowValue)>, reply: Value) -> (HttpRequest, FlowValue) {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, reply));
    let mut inp = vec![("api_key", secret("jig-key"))];
    inp.extend(extra);
    let v = run(&reg, ty, output, inputs(inp)).await.unwrap_or_else(|e| panic!("{ty}: {e}"));
    let r = mock.requests().remove(0);
    assert_eq!(r.header_value("x-api-key"), Some("jig-key"), "{ty}");
    (r, v)
}

#[tokio::test]
async fn jigsawstack_json_endpoints_post_the_documented_bodies() {
    let (r, v) = jigsaw("JigsawStackAIScraper", "scrape_results", vec![("url", "https://x.test".into()), ("element_prompts", "Plan price, Plan title".into())], json!({"success": true, "data": []})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/ai/scrape");
    assert_eq!(body(&r), json!({"url": "https://x.test", "element_prompts": ["Plan price", "Plan title"]}));
    assert_eq!(data(&v).data["success"], true);

    let (r, v) = jigsaw("JigsawStackAISearch", "search_results", vec![("query", "rust".into()), ("safe_search", "strict".into())], json!({"success": true, "ai_overview": "ov", "results": [{"title": "t"}], "is_safe": true})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/web/search");
    assert_eq!(body(&r)["query"], "rust");
    assert_eq!(body(&r)["safe_search"], "strict");
    assert_eq!(data(&v).data["ai_overview"], "ov");
    let (_, v) = jigsaw("JigsawStackAISearch", "content_text", vec![("query", "rust".into())], json!({"success": true, "ai_overview": "ov"})).await;
    assert_eq!(v.to_text().unwrap(), "ov");

    let (r, _) = jigsaw("JigsawStackNSFW", "nsfw_result", vec![("url", "https://x/i.png".into())], json!({"success": true, "nsfw": false})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/validate/nsfw");
    assert_eq!(body(&r), json!({"url": "https://x/i.png"}));

    let (r, _) = jigsaw("JigsawStackObjectDetection", "object_detection_results", vec![("url", "https://x/i.png".into()), ("prompts", "cat, dog".into())], json!({"success": true})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/object_detection");
    assert_eq!(body(&r)["prompts"], json!(["cat", "dog"]));
    assert_eq!(body(&r)["annotated_image"], true);

    let (r, v) = jigsaw("JigsawStackSentiment", "sentiment_data", vec![("text", "great".into())], json!({"success": true, "sentiment": {"sentiment": "Positive", "emotion": "joy", "score": 0.9}, "sentences": []})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/ai/sentiment");
    assert_eq!(data(&v).data["sentiment"], "Positive");
    let (_, v) = jigsaw("JigsawStackSentiment", "sentiment_text", vec![("text", "great".into())], json!({"success": true, "sentiment": {"sentiment": "Positive", "emotion": "joy", "score": 0.9}, "sentences": [{"text": "great", "sentiment": "Positive", "emotion": "joy", "score": 0.9}]})).await;
    assert!(v.to_text().unwrap().contains("Overall Sentiment: Positive"));

    let (r, _) = jigsaw("JigsawStackTextToSQL", "sql_query", vec![("prompt", "all users older than 30".into()), ("sql_schema", "create table users(age int)".into())], json!({"success": true, "sql": "select 1"})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/ai/sql");
    assert_eq!(body(&r)["sql_schema"], "create table users(age int)");

    let (r, _) = jigsaw("JigsawStackTextTranslate", "translation_results", vec![("target_language", "fr".into()), ("text", FlowValue::List(vec!["hello".into(), "bye".into()]))], json!({"success": true, "translated_text": ["bonjour", "au revoir"]})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/ai/translate");
    assert_eq!(body(&r), json!({"target_language": "fr", "text": ["hello", "bye"]}));

    let (r, _) = jigsaw("JigsawStackVOCR", "vocr_results", vec![("url", "https://x/d.pdf".into()), ("prompts", "total".into()), ("page_range_start", FlowValue::Number(1.into())), ("page_range_end", FlowValue::Number(2.into()))], json!({"success": true})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/vocr");
    assert_eq!(body(&r), json!({"url": "https://x/d.pdf", "prompt": ["total"], "page_range": [1, 2]}));

    let (r, v) = jigsaw("JigsawStackImageGeneration", "image_generation_results", vec![("prompt", "a cat".into()), ("aspect_ratio", "16:9".into()), ("seed", FlowValue::Number(7.into())), ("negative_prompt", "dog".into())], json!({"success": true, "url": "https://img/x.png"})).await;
    assert_eq!(r.url, "https://api.jigsawstack.com/v1/ai/image_generation");
    let b = body(&r);
    assert_eq!(b["return_type"], "url");
    assert_eq!(b["advance_config"], json!({"negative_prompt": "dog", "seed": 7}));
    assert_eq!(data(&v).data["url"], "https://img/x.png");
}

#[tokio::test]
async fn jigsawstack_file_upload_and_read() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.png"), b"\x89PNG\r\n\x1a\nxx").unwrap();
    let mock = MockTransport::new();
    mock.push(MockResponse::json(200, json!({"key": "k1.png", "url": "https://api.jigsawstack.com/v1/store/file/read/k1.png", "size": 10})));
    mock.push(MockResponse::text(200, "readback").with_header("content-type", "text/plain"));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()).with_file_root(dir.path()));
    let v = run(&reg, "JigsawStackFileUpload", "file_upload_result", inputs(vec![("api_key", secret("jig-key")), ("file", "p.png".into()), ("key", "k1.png".into())])).await.unwrap();
    assert_eq!(data(&v).data["key"], "k1.png");
    let up = &mock.requests()[0];
    assert_eq!(up.url, "https://api.jigsawstack.com/v1/store/file?key=k1.png&overwrite=true&temp_public_url=false");
    assert_eq!(up.header_value("content-type"), Some("image/png"));
    assert_eq!(up.header_value("x-api-key"), Some("jig-key"));
    let v = run(&reg, "JigsawStackFileRead", "file_path", inputs(vec![("api_key", secret("jig-key")), ("key", "k1.png".into())])).await.unwrap();
    let d = data(&v);
    assert_eq!(mock.requests()[1].url, "https://api.jigsawstack.com/v1/store/file/read/k1.png");
    assert_eq!(d.data["file_extension"], ".txt");
    assert_eq!(std::fs::read(d.data["file_path"].as_str().unwrap()).unwrap(), b"readback");
}

#[tokio::test]
async fn jigsawstack_validation_and_failures() {
    let (mock, reg) = mock_reg();
    let e = run(&reg, "JigsawStackAIScraper", "scrape_results", inputs(vec![("api_key", secret("k")), ("element_prompts", "a".into())])).await.err().unwrap().to_string();
    assert!(e.contains("Either 'url' or 'html'"));
    let e = run(&reg, "JigsawStackAIScraper", "scrape_results", inputs(vec![("api_key", secret("k")), ("url", "https://x".into()), ("element_prompts", "a,b,c,d,e,f".into())])).await.err().unwrap().to_string();
    assert!(e.contains("Maximum of 5"));
    let e = run(&reg, "JigsawStackImageGeneration", "image_generation_results", inputs(vec![("api_key", secret("k")), ("prompt", "x".into()), ("width", FlowValue::Number(100.into()))])).await.err().unwrap().to_string();
    assert!(e.contains("Width must be between 256-1920"));
    let e = run(&reg, "JigsawStackTextToSQL", "sql_query", inputs(vec![("api_key", secret("k")), ("prompt", "x".into())])).await.err().unwrap().to_string();
    assert!(e.contains("sql_schema"));
    assert!(mock.requests().is_empty());
    // HTTP failure -> error data, key redacted
    mock.push(MockResponse::text(403, "forbidden jig-SECRET"));
    let v = run(&reg, "JigsawStackSentiment", "sentiment_data", inputs(vec![("api_key", secret("jig-SECRET")), ("text", "t".into())])).await.unwrap();
    let d = data(&v);
    assert_eq!(d.data["success"], false);
    assert!(!d.data["error"].as_str().unwrap().contains("SECRET"));
    // success:false -> error
    mock.push(MockResponse::json(200, json!({"success": false})));
    let e = run(&reg, "JigsawStackNSFW", "nsfw_result", inputs(vec![("api_key", secret("k")), ("url", "https://x".into())])).await.err().unwrap().to_string();
    assert!(e.contains("unsuccessful"));
}

// ---- VLM Run, EmpirioLabs, Astra -> TwelveLabs ----------------------------------------------

#[tokio::test]
async fn vlmrun_transcribes_a_url_and_polls_the_prediction() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"id": "pred-1", "status": "pending"})));
    mock.push(MockResponse::json(200, json!({"id": "pred-1", "status": "completed", "response": {"segments": [{"audio": {"content": "hello"}}, {"audio": {"content": "world"}}], "metadata": {"duration": 12.5}}, "usage": {"credits_used": 1}})));
    let v = run(&reg, "VLMRunTranscription", "result", inputs(vec![("api_key", secret("vlm-key")), ("media_url", "https://x/a.mp3".into()), ("media_type", "audio".into())])).await.unwrap();
    let d = data(&v);
    assert_eq!(d.data["total_files"], 1);
    assert_eq!(d.data["results"][0]["transcription"], "hello world");
    assert_eq!(d.data["results"][0]["source"], "https://x/a.mp3");
    assert_eq!(d.data["results"][0]["metadata"]["duration"], 12.5);
    let reqs = mock.requests();
    assert_eq!(reqs[0].url, "https://api.vlm.run/v1/audio/generate");
    assert_eq!(reqs[0].header_value("authorization"), Some("Bearer vlm-key"));
    assert_eq!(body(&reqs[0]), json!({"domain": "audio.transcription", "batch": true, "url": "https://x/a.mp3"}));
    assert_eq!(reqs[1].url, "https://api.vlm.run/v1/predictions/pred-1");
}

#[tokio::test]
async fn vlmrun_uploads_files_first_and_reports_missing_input() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("v.mp4"), b"VIDEO").unwrap();
    let mock = MockTransport::new();
    mock.push(MockResponse::json(201, json!({"id": "file-1"})));
    mock.push(MockResponse::json(200, json!({"id": "pred-2", "status": "completed", "response": {"segments": [{"video": {"content": "scene"}, "audio": {"content": "talk"}}]}})));
    let reg = builtin_registry(BuiltinOptions::default().with_transport(mock.clone().arc()).with_file_root(dir.path()));
    let v = run(&reg, "VLMRunTranscription", "result", inputs(vec![("api_key", secret("k")), ("media_files", FlowValue::List(vec!["v.mp4".into()])), ("media_type", "video".into())])).await.unwrap();
    assert_eq!(data(&v).data["results"][0]["transcription"], "scene [Audio: talk]");
    assert_eq!(data(&v).data["results"][0]["filename"], "v.mp4");
    let reqs = mock.requests();
    assert!(reqs[0].url.starts_with("https://api.vlm.run/v1/files"));
    assert!(reqs[0].header_value("content-type").unwrap().starts_with("multipart/form-data"));
    assert_eq!(reqs[1].url, "https://api.vlm.run/v1/video/generate");
    assert_eq!(body(&reqs[1])["file_id"], "file-1");
    let v = run(&reg, "VLMRunTranscription", "result", inputs(vec![("api_key", secret("k"))])).await.unwrap();
    assert_eq!(data(&v).data["error"], "Either media files or media URL must be provided");
}

#[tokio::test]
async fn empiriolabs_image_generation_posts_the_openai_images_body() {
    let (mock, reg) = mock_reg();
    mock.push(MockResponse::json(200, json!({"data": [{"url": "https://img/1.png"}, {"url": "https://img/2.png"}]})));
    let v = run(&reg, "EmpirioLabsImageGeneration", "image_generation_results", inputs(vec![("api_key", secret("emp-key")), ("prompt", "a fox".into()), ("model_name", "flux-2-klein-4b".into()), ("aspect_ratio", "16:9".into()), ("n", FlowValue::Number(2.into())), ("seed", FlowValue::Number(5.into()))])).await.unwrap();
    let d = data(&v);
    assert_eq!(d.data["image_url"], "https://img/1.png");
    assert_eq!(d.data["image_urls"], json!(["https://img/1.png", "https://img/2.png"]));
    let r = &mock.requests()[0];
    assert_eq!(r.url, "https://api.empiriolabs.ai/v1/images/generations");
    assert_eq!(r.header_value("authorization"), Some("Bearer emp-key"));
    assert_eq!(body(r), json!({"model": "flux-2-klein-4b", "prompt": "a fox", "sync": true, "aspect_ratio": "16:9", "n": 2, "seed": 5}));
    // a size wins over the aspect ratio
    mock.push(MockResponse::json(200, json!({"data": [{"b64_json": "QUJD"}]})));
    let v = run(&reg, "EmpirioLabsImageGeneration", "image_generation_results", inputs(vec![("api_key", secret("k")), ("prompt", "x".into()), ("size", "1024x1024".into()), ("aspect_ratio", "1:1".into())])).await.unwrap();
    assert_eq!(data(&v).data["b64_json"], "QUJD");
    assert_eq!(body(&mock.requests()[1])["size"], "1024x1024");
    assert!(body(&mock.requests()[1]).get("aspect_ratio").is_none());
}

#[tokio::test]
async fn astra_results_map_to_the_pegasus_inputs() {
    let (_m, reg) = mock_reg();
    let rows = FlowValue::List(vec![data_of(json!({"text": "a", "metadata": {"other": 1}})), data_of(json!({"text": "b", "metadata": {"index_id": "idx-1", "video_id": "vid-1"}}))]);
    let i = run(&reg, "ConvertAstraToTwelveLabs", "index_id", inputs(vec![("astra_results", rows.clone())])).await.unwrap();
    let v = run(&reg, "ConvertAstraToTwelveLabs", "video_id", inputs(vec![("astra_results", rows)])).await.unwrap();
    assert_eq!(i.to_text().unwrap(), "idx-1");
    assert_eq!(v.to_text().unwrap(), "vid-1");
    let none = run(&reg, "ConvertAstraToTwelveLabs", "video_id", inputs(vec![("astra_results", FlowValue::List(vec![]))])).await.unwrap();
    assert_eq!(none.to_text().unwrap(), "");
}

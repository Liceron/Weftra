//! Template shape tests of the media components: keys, field names, kinds, outputs and methods (Langflow names).

use weftra_core::wire::FrontendNode;
use serde_json::json;

use crate::*;

fn node(ty: &str) -> FrontendNode {
    builtin_registry(BuiltinOptions::default()).frontend_node(ty).unwrap_or_else(|| panic!("{ty} not registered"))
}

fn outs(n: &FrontendNode) -> Vec<(String, String)> {
    n.outputs().iter().map(|o| (o.name_str().to_owned(), o.method_str().to_owned())).collect()
}

fn check(ty: &str, fields: &[&str], outputs: &[(&str, &str)]) {
    let n = node(ty);
    for f in fields {
        assert!(n.field(f).is_some(), "{ty} lacks field {f}");
    }
    let want: Vec<(String, String)> = outputs.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect();
    assert_eq!(outs(&n), want, "{ty} outputs");
}

#[test]
fn assemblyai_templates() {
    check("AssemblyAITranscriptionJobCreator", &["api_key", "audio_file", "audio_file_url", "speech_model", "language_detection", "language_code", "speaker_labels", "speakers_expected", "punctuate", "format_text"], &[("transcript_id", "create_transcription_job")]);
    check("AssemblyAITranscriptionJobPoller", &["api_key", "transcript_id", "polling_interval"], &[("transcription_result", "poll_transcription_job")]);
    check("AssemblyAIGetSubtitles", &["api_key", "transcription_result", "subtitle_format", "chars_per_caption"], &[("subtitles", "get_subtitles")]);
    check("AssemblyAILeMUR", &["api_key", "transcription_result", "prompt", "final_model", "temperature", "max_output_size", "endpoint", "questions", "transcript_ids"], &[("lemur_response", "run_lemur")]);
    check("AssemblyAIListTranscripts", &["api_key", "limit", "status_filter", "created_on", "throttled_only"], &[("transcript_list", "list_transcripts")]);
    check("AssemblyAITranscriber", &["api_key", "audio_url", "language_code", "poll_timeout", "speaker_labels"], &[("transcript", "transcribe")]);
    let n = node("AssemblyAITranscriptionJobCreator");
    assert!(n.field("api_key").unwrap().is_secret());
    assert_eq!(n.field("audio_file").unwrap().input_type.as_str(), Some("FileInput"));
    assert_eq!(n.field("speech_model").unwrap().options.get().unwrap(), &json!(["best", "nano"]));
    assert_eq!(node("AssemblyAITranscriptionJobPoller").field("transcript_id").unwrap().input_type.as_str(), Some("DataInput"));
    assert_eq!(node("AssemblyAILeMUR").field("endpoint").unwrap().options.get().unwrap(), &json!(["task", "summary", "question-answer"]));
    assert_eq!(node("AssemblyAIGetSubtitles").field("subtitle_format").unwrap().options.get().unwrap(), &json!(["srt", "vtt"]));
    assert_eq!(node("AssemblyAITranscriber").outputs()[0].types_slice(), ["Message"]);
}

#[test]
fn jigsawstack_templates() {
    check("JigsawStackAIScraper", &["api_key", "url", "html", "element_prompts", "root_element_selector"], &[("scrape_results", "scrape")]);
    check("JigsawStackAISearch", &["api_key", "query", "ai_overview", "safe_search", "spell_check"], &[("search_results", "search"), ("content_text", "get_content_text")]);
    check("JigsawStackFileRead", &["api_key", "key"], &[("file_path", "read_and_save_file")]);
    check("JigsawStackFileUpload", &["api_key", "file", "key", "overwrite", "temp_public_url"], &[("file_upload_result", "upload_file")]);
    check("JigsawStackImageGeneration", &["api_key", "prompt", "aspect_ratio", "url", "file_store_key", "width", "height", "steps", "output_format", "negative_prompt", "seed", "guidance"], &[("image_generation_results", "generate_image")]);
    check("JigsawStackNSFW", &["api_key", "url"], &[("nsfw_result", "detect_nsfw")]);
    check("JigsawStackObjectDetection", &["api_key", "prompts", "url", "file_store_key", "annotated_image", "features", "return_type"], &[("object_detection_results", "detect_objects")]);
    check("JigsawStackSentiment", &["api_key", "text"], &[("sentiment_data", "analyze_sentiment"), ("sentiment_text", "get_sentiment_text")]);
    check("JigsawStackTextToSQL", &["api_key", "prompt", "sql_schema", "file_store_key"], &[("sql_query", "generate_sql")]);
    check("JigsawStackTextTranslate", &["api_key", "target_language", "text"], &[("translation_results", "translation")]);
    check("JigsawStackVOCR", &["api_key", "prompts", "url", "file_store_key", "page_range_start", "page_range_end"], &[("vocr_results", "vocr")]);
    let n = node("JigsawStackAISearch");
    assert_eq!(n.field("query").unwrap().input_type.as_str(), Some("QueryInput"));
    assert!(n.field("query").unwrap().tool_mode.is_true());
    assert_eq!(n.field("safe_search").unwrap().options.get().unwrap(), &json!(["moderate", "strict", "off"]));
    assert!(node("JigsawStackTextTranslate").field("text").unwrap().is_list_field());
    assert!(node("JigsawStackAIScraper").field("api_key").unwrap().is_secret());
    assert_eq!(node("JigsawStackAIScraper").field("root_element_selector").unwrap().value, json!("main").into());
    assert_eq!(node("JigsawStackSentiment").outputs()[1].types_slice(), ["Message"]);
}

#[test]
fn vlmrun_empiriolabs_and_astra_templates() {
    check("VLMRunTranscription", &["api_key", "media_type", "media_files", "media_url", "timeout_seconds", "domain"], &[("result", "process_media")]);
    assert!(node("VLMRunTranscription").field("media_files").unwrap().is_list_field());
    check("EmpirioLabsImageGeneration", &["api_key", "prompt", "model_name", "aspect_ratio", "size", "n", "seed", "negative_prompt"], &[("image_generation_results", "generate_image")]);
    assert_eq!(node("EmpirioLabsImageGeneration").field("api_key").unwrap().value, json!("EMPIRIOLABS_API_KEY").into());
    check("ConvertAstraToTwelveLabs", &["astra_results"], &[("index_id", "get_index_id"), ("video_id", "get_video_id")]);
    assert!(node("ConvertAstraToTwelveLabs").field("astra_results").unwrap().is_list_field());
    assert_eq!(node("ConvertAstraToTwelveLabs").outputs()[0].types_slice(), ["Message"]);
}

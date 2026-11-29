//! AssemblyAI components. Base `https://api.assemblyai.com`, header `authorization: <key>`.
//!
//! Vendor docs (confirmed): `POST /v2/upload` (raw `application/octet-stream` body -> `upload_url`), `POST /v2/transcript`
//! (`audio_url`, `speech_model`, `language_detection`, `language_code`, `speaker_labels`, `speakers_expected`, `punctuate`,
//! `format_text`; statuses `queued` / `processing` / `completed` / `error`), `GET /v2/transcript/{id}`, `GET /v2/transcript`
//! (`limit`, `status`, `created_on`, `before_id`, `throttled_only`; `page_details.prev_url` points to older pages),
//! `GET /v2/transcript/{id}/{srt|vtt}?chars_per_caption`
//! (<https://www.assemblyai.com/docs/api-reference/transcripts/list>, `.../files/upload`, `.../transcripts/get-subtitles`).
//! LeMUR (`POST /lemur/v3/generate/{task,summary,question-answer}`) follows the AssemblyAI SDK that Langflow calls; the
//! LeMUR reference pages could not be fetched from the vendor docs, so those request bodies are NOT verified.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use nexura_core::http::HttpRequest;
use weftra_core::value::Data;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::http::{csv_list, read_input_file, send_json, send_text};
use crate::options::BuiltinOptions;
use crate::util::*;

const BASE: &str = "https://api.assemblyai.com";

fn key_input() -> InputSpec {
    InputSpec::secret("api_key", "Assembly API Key").required().info("Your AssemblyAI API key. You can get one from https://www.assemblyai.com/")
}

fn err_data(msg: impl Into<String>) -> FlowValue {
    let mut m = Map::new();
    m.insert("error".into(), Value::String(msg.into()));
    FlowValue::Data(Data::from_map(m))
}

fn api_key(ctx: &ComponentContext) -> Result<String, ComponentError> {
    secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("AssemblyAI API key is required"))
}

fn get(path: &str, key: &str) -> HttpRequest {
    HttpRequest::get(format!("{BASE}{path}")).header("authorization", key)
}

/// A `Data` input's payload map (the output of an earlier AssemblyAI component).
fn data_input(ctx: &ComponentContext, name: &str) -> Result<Option<Data>, ComponentError> {
    Ok(match ctx.input(name) {
        None | Some(FlowValue::Null) => None,
        Some(v) => Some(v.to_data()?),
    })
}

/// Poll `GET /v2/transcript/{id}` until `completed` / `error` (or `budget`).
async fn wait_for_transcript(opts: &BuiltinOptions, key: &str, id: &str, interval: Duration, budget: Duration) -> Result<Value, ComponentError> {
    let started = Instant::now();
    loop {
        let v = send_json(opts, "AssemblyAI get transcript", get(&format!("/v2/transcript/{id}"), key), &[key]).await?;
        match v["status"].as_str() {
            Some("completed") => return Ok(v),
            Some("error") => return Err(ComponentError::build(format!("AssemblyAI transcription failed: {}", v["error"].as_str().unwrap_or("unknown error")))),
            _ => {}
        }
        if started.elapsed() >= budget {
            return Err(ComponentError::build("AssemblyAI: timed out waiting for the transcript"));
        }
        tokio::time::sleep(interval).await;
    }
}

/// Which AssemblyAI component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssemblyKind {
    /// `AssemblyAITranscriptionJobCreator`.
    Start,
    /// `AssemblyAITranscriptionJobPoller`.
    Poll,
    /// `AssemblyAIGetSubtitles`.
    Subtitles,
    /// `AssemblyAILeMUR`.
    Lemur,
    /// `AssemblyAIListTranscripts`.
    List,
    /// `AssemblyAITranscriber` (starter "Meeting Summary").
    Transcriber,
}

/// An AssemblyAI component.
pub struct AssemblyAi {
    opts: BuiltinOptions,
    kind: AssemblyKind,
}

impl AssemblyAi {
    /// Create the component of `kind`.
    pub fn new(opts: BuiltinOptions, kind: AssemblyKind) -> Self {
        Self { opts, kind }
    }

    async fn start(&self, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = api_key(ctx)?;
        let speakers = match opt(ctx, "speakers_expected")? {
            Some(s) => match s.parse::<i64>() {
                Ok(n) => Some(n),
                Err(_) => return Ok(err_data("Error: Expected Number of Speakers must be a valid integer")),
            },
            None => None,
        };
        let audio_url = if let Some(f) = opt(ctx, "audio_file")? {
            let (_, bytes) = match read_input_file(&self.opts, ctx, &f).await {
                Ok(x) => x,
                Err(_) => return Ok(err_data("Error: Audio file not found")),
            };
            let req = HttpRequest::post(format!("{BASE}/v2/upload")).header("authorization", key.clone()).header("content-type", "application/octet-stream").body(bytes);
            match send_json(&self.opts, "AssemblyAI upload", req, &[&key]).await {
                Ok(v) => v["upload_url"].as_str().map(str::to_owned),
                Err(e) => return Ok(err_data(format!("An error occurred: {e}"))),
            }
            .ok_or_else(|| ComponentError::build("AssemblyAI: upload_url missing in the response"))?
        } else if let Some(u) = opt(ctx, "audio_file_url")? {
            u
        } else {
            return Ok(err_data("Error: Either an audio file or an audio URL must be specified"));
        };
        let mut body = json!({
            "audio_url": audio_url,
            "speech_model": opt(ctx, "speech_model")?.unwrap_or_else(|| "best".to_owned()),
            "language_detection": bool_or(ctx, "language_detection", false)?,
            "speaker_labels": bool_or(ctx, "speaker_labels", false)?,
            "punctuate": bool_or(ctx, "punctuate", true)?,
            "format_text": bool_or(ctx, "format_text", true)?,
        });
        if let Some(l) = opt(ctx, "language_code")? {
            body["language_code"] = json!(l);
        }
        if let Some(n) = speakers {
            body["speakers_expected"] = json!(n);
        }
        let req = HttpRequest::post(format!("{BASE}/v2/transcript")).header("authorization", key.clone()).json(&body);
        match send_json(&self.opts, "AssemblyAI transcript", req, &[&key]).await {
            Ok(v) => match v["error"].as_str().filter(|e| !e.is_empty()) {
                Some(e) => Ok(err_data(e)),
                None => {
                    let mut m = Map::new();
                    m.insert("transcript_id".into(), v["id"].clone());
                    Ok(FlowValue::Data(Data::from_map(m)))
                }
            },
            Err(e) => Ok(err_data(format!("An error occurred: {e}"))),
        }
    }

    async fn poll(&self, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = api_key(ctx)?;
        let input = data_input(ctx, "transcript_id")?.ok_or_else(|| ComponentError::MissingInput("transcript_id".into()))?;
        if input.data.get("error").is_some_and(|e| !e.is_null()) {
            return Ok(FlowValue::Data(input));
        }
        let id = input.data.get("transcript_id").and_then(Value::as_str).ok_or_else(|| ComponentError::build("Transcript ID is missing"))?.to_owned();
        let interval = Duration::from_secs_f64(float_opt(ctx, "polling_interval")?.unwrap_or(3.0).max(0.0));
        match wait_for_transcript(&self.opts, &key, &id, interval, Duration::from_secs(1800)).await {
            Ok(v) => {
                let mut obj = v.as_object().cloned().unwrap_or_default();
                let mut sorted = Map::new();
                for k in ["text", "utterances", "id"] {
                    sorted.insert(k.into(), obj.remove(k).unwrap_or(Value::Null));
                }
                sorted.extend(obj);
                Ok(FlowValue::Data(Data::from_map(sorted)))
            }
            Err(e) => Ok(err_data(format!("Getting transcription failed: {e}"))),
        }
    }

    async fn subtitles(&self, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = api_key(ctx)?;
        let input = data_input(ctx, "transcription_result")?.ok_or_else(|| ComponentError::MissingInput("transcription_result".into()))?;
        if input.data.get("error").is_some_and(|e| !e.is_null()) {
            return Ok(FlowValue::Data(input));
        }
        let id = input.data.get("id").and_then(Value::as_str).ok_or_else(|| ComponentError::build("The transcription result has no id"))?.to_owned();
        let fmt = opt(ctx, "subtitle_format")?.unwrap_or_else(|| "srt".to_owned());
        if fmt != "srt" && fmt != "vtt" {
            return Err(ComponentError::build("Subtitle format must be srt or vtt"));
        }
        let chars = int_or(ctx, "chars_per_caption", 0)?.max(0);
        let path = if chars > 0 { format!("/v2/transcript/{id}/{fmt}?chars_per_caption={chars}") } else { format!("/v2/transcript/{id}/{fmt}") };
        match send_text(&self.opts, "AssemblyAI subtitles", get(&path, &key), &[&key]).await {
            Ok(text) => {
                let mut m = Map::new();
                m.insert("subtitles".into(), json!(text));
                m.insert("format".into(), json!(fmt));
                m.insert("transcript_id".into(), json!(id));
                m.insert("chars_per_caption".into(), if chars > 0 { json!(chars) } else { Value::Null });
                Ok(FlowValue::Data(Data::from_map(m)))
            }
            Err(e) => Ok(err_data(format!("Getting transcription failed: {e}"))),
        }
    }

    async fn lemur(&self, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = api_key(ctx)?;
        let given = data_input(ctx, "transcription_result")?;
        let ids_text = opt(ctx, "transcript_ids")?;
        if given.is_none() && ids_text.is_none() {
            return Ok(err_data("Either a Transcription Result or Transcript IDs must be provided"));
        }
        if let Some(g) = &given {
            if g.data.get("error").is_some_and(|e| !e.is_null()) {
                return Ok(FlowValue::Data(g.clone()));
            }
        }
        let endpoint = opt(ctx, "endpoint")?.unwrap_or_else(|| "task".to_owned());
        let prompt = opt(ctx, "prompt")?;
        let questions = opt(ctx, "questions")?;
        if endpoint == "task" && prompt.is_none() {
            return Ok(err_data("No prompt specified"));
        }
        if endpoint == "question-answer" && questions.is_none() {
            return Ok(err_data("No Questions were provided for the question-answer endpoint"));
        }
        // a Transcription Result with an id wins over typed ids, as in Langflow's component
        let ids: Vec<String> = match given.as_ref().and_then(|g| g.data.get("id")).and_then(Value::as_str) {
            Some(id) => vec![id.to_owned()],
            None => ids_text.as_deref().map(csv_list).unwrap_or_default(),
        };
        if ids.is_empty() {
            return Ok(err_data("Either a valid Transcription Result or valid Transcript IDs must be provided"));
        }
        // the transcripts must be completed first
        for id in &ids {
            if let Err(e) = wait_for_transcript(&self.opts, &key, id, Duration::from_secs(3), Duration::from_secs(1800)).await {
                return Ok(err_data(format!("Getting transcriptions failed: {e}")));
            }
        }
        let mut body = json!({
            "transcript_ids": ids,
            "final_model": opt(ctx, "final_model")?.unwrap_or_else(|| "claude3_5_sonnet".to_owned()),
            "temperature": float_opt(ctx, "temperature")?.unwrap_or(0.0),
            "max_output_size": int_or(ctx, "max_output_size", 2000)?,
        });
        let path = match endpoint.as_str() {
            "task" => {
                body["prompt"] = json!(prompt.unwrap_or_default());
                "task"
            }
            "summary" => "summary",
            "question-answer" => {
                body["questions"] = Value::Array(csv_list(&questions.unwrap_or_default()).into_iter().map(|q| json!({"question": q})).collect());
                "question-answer"
            }
            other => return Err(ComponentError::build(format!("Endpoint not supported: {other}"))),
        };
        let req = HttpRequest::post(format!("{BASE}/lemur/v3/generate/{path}")).header("authorization", key.clone()).json(&body);
        match send_json(&self.opts, "AssemblyAI LeMUR", req, &[&key]).await {
            Ok(v) => Ok(FlowValue::Data(Data::from_map(v.as_object().cloned().unwrap_or_default()))),
            Err(e) => Ok(err_data(format!("An Error happened: {e}"))),
        }
    }

    async fn list(&self, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = api_key(ctx)?;
        let limit = int_or(ctx, "limit", 20)?.max(0);
        let status = opt(ctx, "status_filter")?.filter(|s| s != "all");
        let created_on = opt(ctx, "created_on")?;
        let throttled = bool_or(ctx, "throttled_only", false)?;
        let page_limit = if limit == 0 { 100 } else { limit.min(200) };
        let mut before: Option<String> = None;
        let mut out: Vec<FlowValue> = Vec::new();
        loop {
            let mut q = vec![format!("limit={page_limit}")];
            if let Some(s) = &status {
                q.push(format!("status={s}"));
            }
            if let Some(c) = &created_on {
                q.push(format!("created_on={c}"));
            }
            if throttled {
                q.push("throttled_only=true".into());
            }
            if let Some(b) = &before {
                q.push(format!("before_id={b}"));
            }
            let page = match send_json(&self.opts, "AssemblyAI list transcripts", get(&format!("/v2/transcript?{}", q.join("&")), &key), &[&key]).await {
                Ok(p) => p,
                Err(e) => return Ok(FlowValue::List(vec![err_data(format!("An error occurred: {e}"))])),
            };
            for t in page["transcripts"].as_array().cloned().unwrap_or_default() {
                out.push(FlowValue::Data(Data::from_map(t.as_object().cloned().unwrap_or_default())));
            }
            // the previous-page link holds the `before_id` of the older page
            let prev = page["page_details"]["prev_url"].as_str().and_then(|u| url::Url::parse(u).ok()).and_then(|u| u.query_pairs().find(|(k, _)| k == "before_id").map(|(_, v)| v.into_owned()));
            match prev {
                Some(b) if limit == 0 => before = Some(b),
                _ => break,
            }
        }
        Ok(FlowValue::List(out))
    }

    async fn transcriber(&self, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = api_key(ctx)?;
        let url = opt(ctx, "audio_url")?.ok_or_else(|| ComponentError::build("An audio URL is required"))?;
        let speakers = bool_or(ctx, "speaker_labels", false)?;
        let mut body = json!({"audio_url": url, "speaker_labels": speakers});
        if let Some(l) = opt(ctx, "language_code")? {
            body["language_code"] = json!(l);
        } else {
            body["language_detection"] = json!(true);
        }
        let created = send_json(&self.opts, "AssemblyAI transcript", HttpRequest::post(format!("{BASE}/v2/transcript")).header("authorization", key.clone()).json(&body), &[&key]).await?;
        let id = created["id"].as_str().ok_or_else(|| ComponentError::build("AssemblyAI: transcript id missing in the response"))?.to_owned();
        let budget = Duration::from_secs(int_or(ctx, "poll_timeout", 300)?.max(1) as u64);
        let done = wait_for_transcript(&self.opts, &key, &id, Duration::from_secs(3), budget).await?;
        let text = if speakers {
            let lines: Vec<String> = done["utterances"].as_array().map(|u| u.iter().map(|x| format!("Speaker {}: {}", x["speaker"].as_str().unwrap_or("?"), x["text"].as_str().unwrap_or(""))).collect()).unwrap_or_default();
            if lines.is_empty() { done["text"].as_str().unwrap_or("").to_owned() } else { lines.join("\n") }
        } else {
            done["text"].as_str().unwrap_or("").to_owned()
        };
        ctx.set_status(json!({"transcript_id": id}));
        Ok(message_value(text))
    }
}

const AUDIO_TYPES: &[&str] = &["3ga", "8svx", "aac", "ac3", "aif", "aiff", "alac", "amr", "ape", "au", "dss", "flac", "flv", "m4a", "m4b", "m4p", "m4r", "mp3", "mpga", "ogg", "oga", "mogg", "opus", "qcp", "tta", "voc", "wav", "wma", "wv", "webm", "mts", "m2ts", "ts", "mov", "mp2", "mp4", "m4v", "mxf"];

#[async_trait]
impl Component for AssemblyAi {
    fn template(&self) -> ComponentTemplate {
        let mk = |key: &str, display: &str, desc: &str| ComponentTemplate::new(key, display, "assemblyai").description(desc).icon("AssemblyAI");
        match self.kind {
            AssemblyKind::Start => mk("AssemblyAITranscriptionJobCreator", "AssemblyAI Start Transcript", "Create a transcription job for an audio file using AssemblyAI with advanced options")
                .input(key_input())
                .input(InputSpec::file("audio_file", "Audio File", AUDIO_TYPES).required().info("The audio file to transcribe"))
                .input(InputSpec::message_text("audio_file_url", "Audio File URL").advanced().info("The URL of the audio file to transcribe (Can be used instead of a File)"))
                .input(InputSpec::dropdown("speech_model", "Speech Model", &["best", "nano"]).value(json!("best")).advanced().info("The speech model to use for the transcription"))
                .input(InputSpec::bool("language_detection", "Automatic Language Detection").advanced().info("Enable automatic language detection"))
                .input(InputSpec::message_text("language_code", "Language").advanced().info("The language of the audio file. Can be set manually if automatic language detection is disabled. See https://www.assemblyai.com/docs/getting-started/supported-languages for a list of supported language codes."))
                .input(InputSpec::bool("speaker_labels", "Enable Speaker Labels").info("Enable speaker diarization"))
                .input(InputSpec::message_text("speakers_expected", "Expected Number of Speakers").advanced().info("Set the expected number of speakers (optional, enter a number)"))
                .input(InputSpec::bool("punctuate", "Punctuate").value(json!(true)).advanced().info("Enable automatic punctuation"))
                .input(InputSpec::bool("format_text", "Format Text").value(json!(true)).advanced().info("Enable text formatting"))
                .output(OutputDef::new("transcript_id", "Transcript ID", &["Data"]).method("create_transcription_job")),
            AssemblyKind::Poll => mk("AssemblyAITranscriptionJobPoller", "AssemblyAI Poll Transcript", "Poll for the status of a transcription job using AssemblyAI")
                .input(key_input())
                .input(InputSpec::data("transcript_id", "Transcript ID").required().info("The ID of the transcription job to poll"))
                .input(InputSpec::float("polling_interval", "Polling Interval").value(json!(3.0)).advanced().info("The polling interval in seconds"))
                .output(OutputDef::new("transcription_result", "Transcription Result", &["Data"]).method("poll_transcription_job")),
            AssemblyKind::Subtitles => mk("AssemblyAIGetSubtitles", "AssemblyAI Get Subtitles", "Export your transcript in SRT or VTT format for subtitles and closed captions")
                .input(key_input())
                .input(InputSpec::data("transcription_result", "Transcription Result").required().info("The transcription result from AssemblyAI"))
                .input(InputSpec::dropdown("subtitle_format", "Subtitle Format", &["srt", "vtt"]).value(json!("srt")).info("The format of the captions (SRT or VTT)"))
                .input(InputSpec::int("chars_per_caption", "Characters per Caption").value(json!(0)).advanced().info("The maximum number of characters per caption (0 for no limit)"))
                .output(OutputDef::new("subtitles", "Subtitles", &["Data"]).method("get_subtitles")),
            AssemblyKind::Lemur => mk("AssemblyAILeMUR", "AssemblyAI LeMUR", "Apply Large Language Models to spoken data using the AssemblyAI LeMUR framework")
                .input(key_input())
                .input(InputSpec::data("transcription_result", "Transcription Result").required().info("The transcription result from AssemblyAI"))
                .input(InputSpec::multiline("prompt", "Input Prompt").required().info("The text to prompt the model"))
                .input(InputSpec::dropdown("final_model", "Final Model", &["claude3_5_sonnet", "claude3_opus", "claude3_haiku", "claude3_sonnet"]).value(json!("claude3_5_sonnet")).advanced().info("The model that is used for the final prompt after compression is performed"))
                .input(InputSpec::float("temperature", "Temperature").value(json!(0.0)).advanced().info("The temperature to use for the model"))
                .input(InputSpec::int("max_output_size", "Max Output Size").value(json!(2000)).advanced().info("Max output size in tokens, up to 4000"))
                .input(InputSpec::dropdown("endpoint", "Endpoint", &["task", "summary", "question-answer"]).value(json!("task")).advanced().info("The LeMUR endpoint to use. For 'summary' and 'question-answer', no prompt input is needed. See https://www.assemblyai.com/docs/api-reference/lemur/ for more info."))
                .input(InputSpec::multiline("questions", "Questions").advanced().info("Comma-separated list of your questions. Only used if Endpoint is 'question-answer'"))
                .input(InputSpec::multiline("transcript_ids", "Transcript IDs").advanced().info("Comma-separated list of transcript IDs. LeMUR can perform actions over multiple transcripts. If provided, the Transcription Result is ignored."))
                .output(OutputDef::new("lemur_response", "LeMUR Response", &["Data"]).method("run_lemur")),
            AssemblyKind::List => mk("AssemblyAIListTranscripts", "AssemblyAI List Transcripts", "Retrieve a list of transcripts from AssemblyAI with filtering options")
                .input(key_input())
                .input(InputSpec::int("limit", "Limit").value(json!(20)).info("Maximum number of transcripts to retrieve (default: 20, use 0 for all)"))
                .input(InputSpec::dropdown("status_filter", "Status Filter", &["all", "queued", "processing", "completed", "error"]).value(json!("all")).advanced().info("Filter by transcript status"))
                .input(InputSpec::message_text("created_on", "Created On").advanced().info("Only get transcripts created on this date (YYYY-MM-DD)"))
                .input(InputSpec::bool("throttled_only", "Throttled Only").advanced().info("Only get throttled transcripts, overrides the status filter"))
                .output(OutputDef::new("transcript_list", "Transcript List", &["Data"]).method("list_transcripts")),
            AssemblyKind::Transcriber => ComponentTemplate::new("AssemblyAITranscriber", "AssemblyAI Transcriber", "assemblyai")
                .description("Transcribe an audio file with AssemblyAI via its current REST API.")
                .icon("mic")
                .input(InputSpec::secret("api_key", "AssemblyAI API Key").required().attr("load_from_db", json!(false)))
                .input(InputSpec::message_text("audio_url", "Audio URL").required().value(json!("https://assembly.ai/wildfires.mp3")))
                .input(InputSpec::message_text("language_code", "Language Code").advanced().info("Leave empty for automatic language detection."))
                .input(InputSpec::int("poll_timeout", "Poll Timeout (s)").value(json!(300)).advanced())
                .input(InputSpec::bool("speaker_labels", "Speaker Labels").value(json!(false)).advanced())
                .output(OutputDef::new("transcript", "Transcript", &["Message"]).method("transcribe")),
        }
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        match self.kind {
            AssemblyKind::Start => self.start(ctx).await,
            AssemblyKind::Poll => self.poll(ctx).await,
            AssemblyKind::Subtitles => self.subtitles(ctx).await,
            AssemblyKind::Lemur => self.lemur(ctx).await,
            AssemblyKind::List => self.list(ctx).await,
            AssemblyKind::Transcriber => self.transcriber(ctx).await,
        }
    }
}

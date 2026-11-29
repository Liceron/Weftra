//! `VLMRunTranscription`, `EmpirioLabsImageGeneration` and `ConvertAstraToTwelveLabs`.
//!
//! VLM Run (OpenAPI spec <https://api.vlm.run/openapi.json>, confirmed): `Authorization: Bearer <key>`,
//! `POST /v1/files` (multipart `file`, query `purpose`) -> file record, `POST /v1/audio/generate` and
//! `POST /v1/video/generate` (JSON `{domain, url | file_id, batch}`; the audio schema is documented, the video request
//! schema was cut off in the spec and is assumed identical), `GET /v1/predictions/{id}` (status `pending`, `enqueued`,
//! `running`, `completed`, `failed`, `paused`; fields `response`, `usage`, `error`). The `id` of the uploaded file record is
//! read from the upload answer (its schema was not readable).
//!
//! EmpirioLabs image generation: `POST https://api.empiriolabs.ai/v1/images/generations` with the OpenAI images body plus
//! `sync: true`, as in the Langflow bundle (the vendor docs site was not consulted: the bundle source is the reference).

use std::time::{Duration, Instant};

use async_trait::async_trait;
use nexura_core::http::HttpRequest;
use weftra_core::value::Data;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::http::{multipart, read_input_file, send_json};
use crate::options::BuiltinOptions;
use crate::util::*;

const VLMRUN_BASE: &str = "https://api.vlm.run";
const EMPIRIO_BASE: &str = "https://api.empiriolabs.ai/v1";

fn err_data(msg: impl Into<String>) -> FlowValue {
    let mut m = Map::new();
    m.insert("error".into(), Value::String(msg.into()));
    FlowValue::Data(Data::from_map(m))
}

/// `VLMRunTranscription`.
pub struct VlmRunTranscription {
    opts: BuiltinOptions,
}

impl VlmRunTranscription {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }

    async fn process_one(&self, ctx: &ComponentContext, key: &str, media: &str, source: &str, is_file: bool) -> Result<Value, ComponentError> {
        let media_type = opt(ctx, "media_type")?.unwrap_or_else(|| "audio".to_owned());
        let domain = format!("{media_type}.{}", opt(ctx, "domain")?.unwrap_or_else(|| "transcription".to_owned()));
        let mut body = json!({"domain": domain, "batch": true});
        if is_file {
            let (name, bytes) = read_input_file(&self.opts, ctx, media).await?;
            let (ct, data) = multipart(&[], &[("file", &name, bytes)]);
            let up = send_json(&self.opts, "VLM Run file upload", HttpRequest::post(format!("{VLMRUN_BASE}/v1/files?purpose=assistants")).bearer(key).header("content-type", ct).body(data), &[key]).await?;
            let id = up["id"].as_str().ok_or_else(|| ComponentError::build("VLM Run: the upload answer has no file id"))?;
            body["file_id"] = json!(id);
        } else {
            body["url"] = json!(media);
        }
        let created = send_json(&self.opts, "VLM Run generate", HttpRequest::post(format!("{VLMRUN_BASE}/v1/{media_type}/generate")).bearer(key).json(&body), &[key]).await?;
        let id = created["id"].as_str().map(str::to_owned);
        let mut pred = created;
        if let Some(id) = &id {
            let budget = Duration::from_secs(int_or(ctx, "timeout_seconds", 600)?.max(1) as u64);
            let started = Instant::now();
            loop {
                match pred["status"].as_str() {
                    Some("completed") => break,
                    Some("failed") => return Err(ComponentError::build(format!("VLM Run prediction failed: {}", pred["error"].as_str().unwrap_or("unknown error")))),
                    _ => {}
                }
                if started.elapsed() >= budget {
                    return Err(ComponentError::build("VLM Run: timed out waiting for the prediction"));
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                pred = send_json(&self.opts, "VLM Run prediction", HttpRequest::get(format!("{VLMRUN_BASE}/v1/predictions/{id}")).bearer(key), &[key]).await?;
            }
        }
        let response = pred["response"].clone();
        let mut parts: Vec<String> = Vec::new();
        for seg in response["segments"].as_array().cloned().unwrap_or_default() {
            if media_type == "audio" {
                if let Some(a) = seg.get("audio") {
                    parts.push(a["content"].as_str().unwrap_or("").to_owned());
                }
            } else if let Some(v) = seg.get("video") {
                parts.push(v["content"].as_str().unwrap_or("").to_owned());
                if let Some(a) = seg["audio"]["content"].as_str().filter(|c| !c.trim().is_empty()) {
                    parts.push(format!("[Audio: {a}]"));
                }
            }
        }
        let mut result = json!({
            "prediction_id": id,
            "transcription": parts.join(" "),
            "full_response": response,
            "metadata": {"media_type": media_type, "duration": response["metadata"]["duration"].as_f64().unwrap_or(0.0)},
            "usage": pred["usage"].clone(),
            "status": pred["status"].as_str().unwrap_or("completed"),
        });
        let remote = ["http://", "https://", "s3://", "gs://", "ftp://", "ftps://"].iter().any(|p| source.starts_with(p));
        result[if remote { "source" } else { "filename" }] = json!(source);
        Ok(result)
    }
}

#[async_trait]
impl Component for VlmRunTranscription {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("VLMRunTranscription", "VLM Run Transcription", "vlmrun")
            .description("Extract structured data from audio and video using [VLM Run AI](https://app.vlm.run)")
            .icon("VLMRun")
            .input(InputSpec::secret("api_key", "VLM Run API Key").required().info("Get your API key from https://app.vlm.run"))
            .input(InputSpec::dropdown("media_type", "Media Type", &["audio", "video"]).value(json!("audio")).info("Select the type of media to process"))
            .input(InputSpec::file("media_files", "Media Files", &["mp3", "wav", "m4a", "flac", "ogg", "opus", "webm", "aac", "mp4", "mov", "avi", "mkv", "flv", "wmv", "m4v"]).list().info("Upload one or more audio/video files"))
            .input(InputSpec::message_text("media_url", "Media URL").advanced().info("URL to media file (alternative to file upload)"))
            .input(InputSpec::int("timeout_seconds", "Timeout (seconds)").value(json!(600)).advanced().info("Maximum time to wait for processing completion"))
            .input(InputSpec::dropdown("domain", "Processing Domain", &["transcription"]).value(json!("transcription")).advanced().info("Select the processing domain"))
            .output(OutputDef::new("result", "Result", &["Data"]).method("process_media"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("VLM Run API key is required"))?;
        let files: Vec<String> = match ctx.input("media_files") {
            Some(FlowValue::List(l)) => l.iter().filter_map(|v| v.to_text().ok()).filter(|s| !s.trim().is_empty()).collect(),
            Some(FlowValue::Null) | None => vec![],
            Some(v) => v.to_text().ok().filter(|s| !s.trim().is_empty()).into_iter().collect(),
        };
        let url = opt(ctx, "media_url")?;
        if files.is_empty() && url.is_none() {
            return Ok(err_data("Either media files or media URL must be provided"));
        }
        let mut results = Vec::new();
        let outcome: Result<(), ComponentError> = async {
            if !files.is_empty() {
                for f in &files {
                    let name = f.rsplit(['/', '\\']).next().unwrap_or(f).to_owned();
                    results.push(self.process_one(ctx, &key, f, &name, true).await?);
                }
            } else if let Some(u) = &url {
                results.push(self.process_one(ctx, &key, u, u, false).await?);
            }
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            return Ok(err_data(format!("Processing failed: {e}")));
        }
        let total = results.len();
        ctx.set_status(json!(format!("Successfully processed {total} file(s)")));
        let mut m = Map::new();
        m.insert("results".into(), Value::Array(results));
        m.insert("total_files".into(), json!(total));
        Ok(FlowValue::Data(Data::from_map(m)))
    }
}

/// `EmpirioLabsImageGeneration`.
pub struct EmpirioLabsImageGeneration {
    opts: BuiltinOptions,
}

impl EmpirioLabsImageGeneration {
    /// Create the component.
    pub fn new(opts: BuiltinOptions) -> Self {
        Self { opts }
    }
}

const EMPIRIO_IMAGE_MODELS: &[&str] = &["seedream-5-0-lite", "qwen-image-2-0", "flux-2-klein-4b", "amazon-nova-canvas", "hunyuan-image-3", "wan2-7-image", "janus-pro-deepseek"];

#[async_trait]
impl Component for EmpirioLabsImageGeneration {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("EmpirioLabsImageGeneration", "EmpirioLabs AI Image Generation", "empiriolabs")
            .description("Generate an image from a text prompt using EmpirioLabs AI image models such as Seedream, Qwen-Image, FLUX, Nova Canvas, and HunyuanImage.")
            .icon("EmpirioLabs")
            .input({ let mut k = InputSpec::secret("api_key", "EmpirioLabs API Key").required().real_time_refresh().info("The EmpirioLabs API Key to use for EmpirioLabs AI image models."); k.value = Some(json!("EMPIRIOLABS_API_KEY")); k })
            .input(InputSpec::message_text("prompt", "Prompt").required().tool_mode().info("The text prompt to generate the image from."))
            .input(InputSpec::dropdown("model_name", "Model", EMPIRIO_IMAGE_MODELS).value(json!(EMPIRIO_IMAGE_MODELS[0])).required().attr("refresh_button", json!(true)).info("The EmpirioLabs image model to use for generation."))
            .input(InputSpec::dropdown("aspect_ratio", "Aspect Ratio", &["1:1", "16:9", "9:16", "4:3", "3:4", "3:2", "2:3", "21:9", "9:21"]).value(json!("1:1")).info("The aspect ratio of the generated image. Used when the selected model supports it."))
            .input(InputSpec::message_text("size", "Size").advanced().info("Optional explicit pixel size such as '1024x1024'. Takes priority over aspect ratio when the selected model supports an explicit size."))
            .input(InputSpec::int("n", "Number of Images").value(json!(1)).info("The number of images to generate."))
            .input(InputSpec::int("seed", "Seed").tool_mode().advanced().info("Makes generation deterministic. Using the same seed and parameters produces the same image each time. Used when the selected model supports it."))
            .input(InputSpec::message_text("negative_prompt", "Negative Prompt").tool_mode().advanced().info("The text prompt describing what to avoid in the generated image. Used when the selected model supports it."))
            .output(OutputDef::new("image_generation_results", "Image Generation Results", &["Data"]).method("generate_image"))
    }

    async fn run_output(&self, _o: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("An EmpirioLabs API key is required to generate images."))?;
        let prompt = opt(ctx, "prompt")?.ok_or_else(|| ComponentError::build("A non-empty prompt is required to generate an image."))?;
        let model = opt(ctx, "model_name")?.unwrap_or_else(|| EMPIRIO_IMAGE_MODELS[0].to_owned());
        let mut body = json!({"model": model, "prompt": prompt, "sync": true});
        if let Some(s) = opt(ctx, "size")? {
            body["size"] = json!(s);
        } else if let Some(a) = opt(ctx, "aspect_ratio")? {
            body["aspect_ratio"] = json!(a);
        }
        if let Some(n) = int_opt(ctx, "n")?.filter(|n| *n != 0) {
            body["n"] = json!(n);
        }
        if let Some(s) = int_opt(ctx, "seed")?.filter(|s| *s != 0) {
            body["seed"] = json!(s);
        }
        if let Some(n) = opt(ctx, "negative_prompt")? {
            body["negative_prompt"] = json!(n);
        }
        let req = HttpRequest::post(format!("{EMPIRIO_BASE}/images/generations")).bearer(&key).json(&body).timeout(Some(Duration::from_secs(300)));
        let result = match send_json(&self.opts, "EmpirioLabs image generation", req, &[&key]).await {
            Ok(v) => v,
            Err(e) => {
                let mut m = Map::new();
                m.insert("error".into(), json!(e.to_string()));
                m.insert("success".into(), json!(false));
                return Ok(FlowValue::Data(Data::from_map(m)));
            }
        };
        let items = result["data"].as_array().filter(|a| !a.is_empty()).ok_or_else(|| ComponentError::build("EmpirioLabs API did not return any generated image."))?;
        let urls: Vec<Value> = items.iter().filter_map(|i| i["url"].as_str()).map(|u| json!(u)).collect();
        let mut out = result.as_object().cloned().unwrap_or_default();
        if let Some(u) = items[0]["url"].as_str() {
            out.insert("image_url".into(), json!(u));
            ctx.set_status(json!(u));
        } else if let Some(b) = items[0]["b64_json"].as_str() {
            out.insert("b64_json".into(), json!(b));
        }
        if !urls.is_empty() {
            out.insert("image_urls".into(), Value::Array(urls));
        }
        Ok(FlowValue::Data(Data::from_map(out)))
    }
}

/// `ConvertAstraToTwelveLabs`: the first Astra DB result carrying `index_id` and `video_id` metadata.
pub struct ConvertAstraToTwelveLabs;

#[async_trait]
impl Component for ConvertAstraToTwelveLabs {
    fn template(&self) -> ComponentTemplate {
        ComponentTemplate::new("ConvertAstraToTwelveLabs", "Convert Astra DB to Pegasus Input", "twelvelabs")
            .description("Converts Astra DB search results to inputs compatible with TwelveLabs Pegasus.")
            .icon("TwelveLabs")
            .input(InputSpec::handle("astra_results", "Astra DB Results", &["Data", "JSON"]).list().required().info("Search results from Astra DB component"))
            .output(OutputDef::new("index_id", "Index ID", &["Message"]).method("get_index_id"))
            .output(OutputDef::new("video_id", "Video ID", &["Message"]).method("get_video_id"))
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let mut index_id = String::new();
        let mut video_id = String::new();
        for d in input_data_items(ctx, "astra_results")? {
            // metadata may be nested under `metadata` (Astra rows) or flat
            let meta = d.data.get("metadata").and_then(Value::as_object).unwrap_or(&d.data);
            index_id = meta.get("index_id").and_then(Value::as_str).unwrap_or("").to_owned();
            video_id = meta.get("video_id").and_then(Value::as_str).unwrap_or("").to_owned();
            if !index_id.is_empty() && !video_id.is_empty() {
                break;
            }
        }
        Ok(message_value(if output == "index_id" { index_id } else { video_id }))
    }
}

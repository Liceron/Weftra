//! JigsawStack components. Base `https://api.jigsawstack.com`, header `x-api-key`, JSON bodies.
//!
//! Endpoints confirmed against the vendor docs (<https://jigsawstack.com/docs/api-reference/>): `POST /v1/ai/scrape`,
//! `POST /v1/web/search`, `POST /v1/store/file` (raw body, query `key`, `overwrite`, `temp_public_url`),
//! `GET /v1/store/file/read/{key}`, `POST /v1/ai/image_generation` (`advance_config`, `return_type`), `POST /v1/validate/nsfw`,
//! `POST /v1/ai/sentiment`, `POST /v1/ai/sql`, `POST /v1/ai/translate`, `POST /v1/vocr` and
//! **`POST /v1/object_detection`** (the spec text says `/v1/ai/object_detection`; the vendor reference says
//! `/v1/object_detection`, which is used). Transport failures and non-2xx answers become `Data{error, success:false}` like
//! Langflow's `JigsawStackError` handling; an answer with `success: false` is an error.

use async_trait::async_trait;
use nexura_core::http::HttpRequest;
use weftra_core::value::Data;
use weftra_core::{Component, ComponentContext, ComponentError, ComponentTemplate, FlowValue, InputKind, InputSpec, OutputDef};
use serde_json::{json, Map, Value};

use super::http::{csv_list, read_input_file, send_json};
use crate::options::BuiltinOptions;
use crate::util::*;

const BASE: &str = "https://api.jigsawstack.com";

/// Which JigsawStack component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JigsawKind {
    /// `JigsawStackAIScraper`.
    Scraper,
    /// `JigsawStackAISearch`.
    Search,
    /// `JigsawStackFileRead`.
    FileRead,
    /// `JigsawStackFileUpload`.
    FileUpload,
    /// `JigsawStackImageGeneration`.
    ImageGeneration,
    /// `JigsawStackNSFW`.
    Nsfw,
    /// `JigsawStackObjectDetection`.
    ObjectDetection,
    /// `JigsawStackSentiment`.
    Sentiment,
    /// `JigsawStackTextToSQL`.
    TextToSql,
    /// `JigsawStackTextTranslate`.
    Translate,
    /// `JigsawStackVOCR`.
    Vocr,
}

/// A JigsawStack component.
pub struct JigsawStack {
    opts: BuiltinOptions,
    kind: JigsawKind,
}

impl JigsawStack {
    /// Create the component of `kind`.
    pub fn new(opts: BuiltinOptions, kind: JigsawKind) -> Self {
        Self { opts, kind }
    }
}

fn err_value(msg: impl std::fmt::Display) -> FlowValue {
    let mut m = Map::new();
    m.insert("error".into(), json!(msg.to_string()));
    m.insert("success".into(), json!(false));
    FlowValue::Data(Data::from_map(m))
}

fn to_data(v: Value) -> FlowValue {
    FlowValue::Data(Data::from_map(v.as_object().cloned().unwrap_or_default()))
}

fn ok_or_fail(v: &Value) -> Result<(), ComponentError> {
    if v.get("success").and_then(Value::as_bool).unwrap_or(false) {
        Ok(())
    } else {
        Err(ComponentError::build("JigsawStack API returned unsuccessful response"))
    }
}

fn key_input() -> InputSpec {
    InputSpec::secret("api_key", "JigsawStack API Key").required().info("Your JigsawStack API key for authentication")
}

fn post(path: &str, key: &str, body: &Value) -> HttpRequest {
    HttpRequest::post(format!("{BASE}{path}")).header("x-api-key", key).json(body)
}

/// Prompts: one string, or comma separated.
fn prompts(s: &str) -> Value {
    json!(csv_list(s))
}

fn guess_mime(name: &str) -> &'static str {
    match name.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("pdf") => "application/pdf",
        Some("mp4") => "video/mp4",
        Some("mp3") => "audio/mpeg",
        Some("txt") => "text/plain",
        Some("docx") => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        Some("xlsx") => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

fn extension_of(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        ".jpg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ".png"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ".gif"
    } else if bytes.starts_with(b"%PDF") {
        ".pdf"
    } else if bytes.starts_with(b"PK\x03\x04") {
        ".zip"
    } else if bytes.starts_with(b"RIFF") && bytes.len() > 12 && &bytes[8..12] == b"WEBP" {
        ".webp"
    } else if std::str::from_utf8(bytes).is_ok() {
        ".txt"
    } else {
        ".bin"
    }
}

impl JigsawStack {
    #[allow(clippy::result_large_err)] // the error is the component's own output value, returned as-is
    async fn call(&self, what: &str, req: HttpRequest, key: &str) -> Result<Value, FlowValue> {
        send_json(&self.opts, what, req, &[key]).await.map_err(err_value)
    }

    async fn run_kind(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        let key = secret_opt(ctx, "api_key").ok_or_else(|| ComponentError::build("JigsawStack API key is required"))?;
        macro_rules! call {
            ($what:expr, $req:expr) => {
                match self.call($what, $req, &key).await {
                    Ok(v) => v,
                    Err(e) => return Ok(e),
                }
            };
        }
        match self.kind {
            JigsawKind::Scraper => {
                let (url, html) = (opt(ctx, "url")?, opt(ctx, "html")?);
                if url.is_none() && html.is_none() {
                    return Err(ComponentError::build("Either 'url' or 'html' must be provided for scraping"));
                }
                let el = csv_list(&opt(ctx, "element_prompts")?.unwrap_or_default());
                if el.is_empty() {
                    return Err(ComponentError::build("Element prompts cannot be empty"));
                }
                if el.len() > 5 {
                    return Err(ComponentError::build("Maximum of 5 element prompts allowed"));
                }
                let mut b = json!({"element_prompts": el});
                if let Some(u) = url {
                    b["url"] = json!(u);
                }
                if let Some(h) = html {
                    b["html"] = json!(h);
                }
                if let Some(r) = opt(ctx, "root_element_selector")? {
                    b["root_element_selector"] = json!(r);
                }
                let v = call!("JigsawStack scrape", post("/v1/ai/scrape", &key, &b));
                ok_or_fail(&v)?;
                Ok(to_data(v))
            }
            JigsawKind::Search => {
                let q = opt(ctx, "query")?.ok_or_else(|| ComponentError::build("A query is required"))?;
                let b = json!({"query": q, "ai_overview": bool_or(ctx, "ai_overview", true)?, "safe_search": opt(ctx, "safe_search")?.unwrap_or_else(|| "off".into()), "spell_check": bool_or(ctx, "spell_check", true)?});
                let v = call!("JigsawStack search", post("/v1/web/search", &key, &b));
                ok_or_fail(&v)?;
                if output == "content_text" {
                    return Ok(message_value(v["ai_overview"].as_str().unwrap_or("")));
                }
                Ok(to_data(json!({"query": q, "ai_overview": v["ai_overview"].as_str().unwrap_or(""), "spell_fixed": v["spell_fixed"].as_bool().unwrap_or(false), "is_safe": v["is_safe"].as_bool().unwrap_or(true), "results": v["results"].clone(), "success": true})))
            }
            JigsawKind::FileRead => {
                let k = opt(ctx, "key")?.ok_or_else(|| ComponentError::build("Key is required to read a file from JigsawStack File Storage."))?;
                let enc: String = url::form_urlencoded::byte_serialize(k.as_bytes()).collect();
                let req = HttpRequest::get(format!("{BASE}/v1/store/file/read/{enc}")).header("x-api-key", key.clone());
                let resp = match self.opts.transport_or_default().send(req).await {
                    Ok(r) => r,
                    Err(e) => return Ok(err_value(e)),
                };
                if !resp.is_success() {
                    let st = resp.status;
                    let body = resp.text().await.unwrap_or_default();
                    return Ok(err_value(format!("HTTP {st}: {}", nexura_core::http::safe_error_snippet(&body, &[&key]))));
                }
                let bytes = resp.bytes().await.map_err(nx)?;
                let ext = extension_of(&bytes);
                let safe: String = k.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
                let name = format!("jigsawstack_{safe}_{}{ext}", uuid::Uuid::new_v4().simple());
                let path = match &self.opts.file_store {
                    // a multi-user host keeps the file as the caller's own
                    Some(fs) => fs.save(ctx.user_id(), &name, bytes.to_vec(), None).await?.path,
                    None => {
                        let path = self.opts.file_root.clone().unwrap_or_else(std::env::temp_dir).join(&name);
                        std::fs::write(&path, &bytes).map_err(|e| ComponentError::build(format!("cannot write the downloaded file: {e}")))?;
                        path
                    }
                };
                Ok(to_data(json!({"file_path": path.to_string_lossy(), "key": k, "file_extension": ext, "size": bytes.len(), "success": true})))
            }
            JigsawKind::FileUpload => {
                let f = opt(ctx, "file")?.ok_or_else(|| ComponentError::build("A file is required"))?;
                let (name, bytes) = read_input_file(&self.opts, ctx, &f).await?;
                let mut q = vec![format!("overwrite={}", bool_or(ctx, "overwrite", true)?), format!("temp_public_url={}", bool_or(ctx, "temp_public_url", false)?)];
                if let Some(k) = opt(ctx, "key")? {
                    q.insert(0, format!("key={}", url::form_urlencoded::byte_serialize(k.as_bytes()).collect::<String>()));
                }
                let req = HttpRequest::post(format!("{BASE}/v1/store/file?{}", q.join("&"))).header("x-api-key", key.clone()).header("content-type", guess_mime(&name)).body(bytes);
                Ok(to_data(call!("JigsawStack file upload", req)))
            }
            JigsawKind::ImageGeneration => {
                let prompt = opt(ctx, "prompt")?.unwrap_or_default();
                if prompt.is_empty() || prompt.chars().count() > 5000 {
                    return Err(ComponentError::build("Prompts must be between 1-5000 characters."));
                }
                let mut b = json!({"prompt": prompt, "return_type": "url"});
                if let Some(a) = opt(ctx, "aspect_ratio")? {
                    if !["1:1", "16:9", "21:9", "3:2", "2:3", "4:5", "5:4", "3:4", "4:3", "9:16", "9:21"].contains(&a.as_str()) {
                        return Err(ComponentError::build("Aspect ratio must be one of the following: '1:1', '16:9', '21:9', '3:2', '2:3', '4:5', '5:4', '3:4', '4:3', '9:16', '9:21'."));
                    }
                    b["aspect_ratio"] = json!(a);
                }
                for (f, lo, hi, label) in [("width", 256, 1920, "Width"), ("height", 256, 1920, "Height"), ("steps", 1, 90, "Steps")] {
                    if let Some(n) = int_opt(ctx, f)?.filter(|n| *n != 0) {
                        if n < lo || n > hi {
                            return Err(ComponentError::build(format!("{label} must be between {lo}-{hi}.")));
                        }
                        b[f] = json!(n);
                    }
                }
                for f in ["url", "file_store_key", "output_format"] {
                    if let Some(v) = opt(ctx, f)? {
                        b[f] = json!(v);
                    }
                }
                let mut adv = Map::new();
                if let Some(n) = opt(ctx, "negative_prompt")? {
                    adv.insert("negative_prompt".into(), json!(n));
                }
                if let Some(s) = int_opt(ctx, "seed")?.filter(|s| *s != 0) {
                    adv.insert("seed".into(), json!(s));
                }
                if let Some(g) = int_opt(ctx, "guidance")?.filter(|g| *g != 0) {
                    adv.insert("guidance".into(), json!(g));
                }
                if !adv.is_empty() {
                    b["advance_config"] = Value::Object(adv);
                }
                let v = call!("JigsawStack image generation", post("/v1/ai/image_generation", &key, &b));
                if v["url"].as_str().is_none_or(|u| u.trim().is_empty()) {
                    return Err(ComponentError::build("JigsawStack API returned unsuccessful response"));
                }
                Ok(to_data(v))
            }
            JigsawKind::Nsfw => {
                let u = opt(ctx, "url")?.ok_or_else(|| ComponentError::build("A URL is required"))?;
                let v = call!("JigsawStack NSFW", post("/v1/validate/nsfw", &key, &json!({"url": u})));
                ok_or_fail(&v)?;
                Ok(to_data(v))
            }
            JigsawKind::ObjectDetection => {
                let (url, fk) = (opt(ctx, "url")?, opt(ctx, "file_store_key")?);
                if url.is_none() && fk.is_none() {
                    return Err(ComponentError::build("Either URL or File Store Key must be provided to perform object detection"));
                }
                let mut b = json!({"annotated_image": bool_or(ctx, "annotated_image", true)?});
                if let Some(p) = opt(ctx, "prompts")? {
                    b["prompts"] = prompts(&p);
                }
                if let Some(u) = url {
                    b["url"] = json!(u);
                }
                if let Some(k) = fk {
                    b["file_store_key"] = json!(k);
                }
                match ctx.input("features").map(FlowValue::to_json_value) {
                    Some(Value::Array(a)) if !a.is_empty() => b["features"] = Value::Array(a),
                    Some(Value::String(s)) if !s.trim().is_empty() => b["features"] = json!([s.trim()]),
                    _ => {}
                }
                if let Some(r) = opt(ctx, "return_type")? {
                    b["return_type"] = json!(r);
                }
                let v = call!("JigsawStack object detection", post("/v1/object_detection", &key, &b));
                ok_or_fail(&v)?;
                Ok(to_data(v))
            }
            JigsawKind::Sentiment => {
                let text = opt(ctx, "text")?.ok_or_else(|| ComponentError::build("Text is required"))?;
                let v = call!("JigsawStack sentiment", post("/v1/ai/sentiment", &key, &json!({"text": text})));
                ok_or_fail(&v)?;
                let s = &v["sentiment"];
                let (sent, emo, score) = (s["sentiment"].as_str().unwrap_or("Unknown"), s["emotion"].as_str().unwrap_or("Unknown"), s["score"].as_f64().unwrap_or(0.0));
                if output == "sentiment_text" {
                    let mut out = format!("Sentiment Analysis Results:\nText: {text}\nOverall Sentiment: {sent}\nEmotion: {emo}\nScore: {score:.3}\n\nSentence-by-sentence Analysis:\n");
                    for (i, x) in v["sentences"].as_array().cloned().unwrap_or_default().iter().enumerate() {
                        out.push_str(&format!("{}. {}\n   Sentiment: {} | Emotion: {} | Score: {:.3}\n", i + 1, x["text"].as_str().unwrap_or(""), x["sentiment"].as_str().unwrap_or("Unknown"), x["emotion"].as_str().unwrap_or("Unknown"), x["score"].as_f64().unwrap_or(0.0)));
                    }
                    return Ok(message_value(out));
                }
                ctx.set_status(json!(format!("Sentiment: {sent} | Emotion: {emo} | Score: {score:.3}")));
                Ok(to_data(json!({"text_analyzed": text, "sentiment": sent, "emotion": emo, "score": score, "sentences": v["sentences"].clone(), "success": true})))
            }
            JigsawKind::TextToSql => {
                let (schema, fk) = (opt(ctx, "sql_schema")?, opt(ctx, "file_store_key")?);
                if schema.is_none() && fk.is_none() {
                    return Err(ComponentError::build("Either 'sql_schema' or 'file_store_key' must be provided"));
                }
                let mut b = json!({"prompt": opt(ctx, "prompt")?.unwrap_or_default()});
                if let Some(s) = schema {
                    b["sql_schema"] = json!(s);
                }
                if let Some(k) = fk {
                    b["file_store_key"] = json!(k);
                }
                let v = call!("JigsawStack text to SQL", post("/v1/ai/sql", &key, &b));
                ok_or_fail(&v)?;
                Ok(to_data(v))
            }
            JigsawKind::Translate => {
                let target = opt(ctx, "target_language")?.ok_or_else(|| ComponentError::build("A target language is required"))?;
                let texts: Vec<String> = match ctx.input("text") {
                    Some(FlowValue::List(l)) => l.iter().filter_map(|x| x.to_text().ok()).collect(),
                    Some(other) => other.to_text().ok().into_iter().collect(),
                    None => vec![],
                };
                if texts.is_empty() {
                    return Err(ComponentError::build("Text is required"));
                }
                let v = call!("JigsawStack translate", post("/v1/ai/translate", &key, &json!({"target_language": target, "text": texts})));
                ok_or_fail(&v)?;
                Ok(to_data(v))
            }
            JigsawKind::Vocr => {
                let mut b = json!({});
                if let Some(p) = opt(ctx, "prompts")? {
                    b["prompt"] = prompts(&p);
                }
                if let Some(u) = opt(ctx, "url")? {
                    b["url"] = json!(u);
                }
                if let Some(k) = opt(ctx, "file_store_key")? {
                    b["file_store_key"] = json!(k);
                }
                if let (Some(s), Some(e)) = (int_opt(ctx, "page_range_start")?.filter(|n| *n != 0), int_opt(ctx, "page_range_end")?.filter(|n| *n != 0)) {
                    b["page_range"] = json!([s, e]);
                }
                let v = call!("JigsawStack VOCR", post("/v1/vocr", &key, &b));
                ok_or_fail(&v)?;
                Ok(to_data(v))
            }
        }
    }
}

#[async_trait]
impl Component for JigsawStack {
    fn template(&self) -> ComponentTemplate {
        let mk = |key: &str, display: &str, desc: &str, doc_slug: &str| {
            let _ = doc_slug;
            ComponentTemplate::new(key, display, "jigsawstack").description(desc).icon("JigsawStack").input(key_input())
        };
        let msg = |n: &str, d: &str, info: &str| InputSpec::message_text(n, d).info(info);
        let out = |n: &str, d: &str, m: &str| OutputDef::new(n, d, &["Data"]).method(m);
        match self.kind {
            JigsawKind::Scraper => mk("JigsawStackAIScraper", "AI Scraper", "Scrape any website instantly and get consistent structured data in seconds without writing any css selector code", "scrape")
                .input(msg("url", "URL", "URL of the page to scrape. Either url or html is required, but not both.").tool_mode())
                .input(msg("html", "HTML", "HTML content to scrape. Either url or html is required, but not both.").tool_mode())
                .input(msg("element_prompts", "Element Prompts", "Items on the page to be scraped (maximum 5). E.g. 'Plan price', 'Plan title'").required().tool_mode())
                .input(msg("root_element_selector", "Root Element Selector", "CSS selector to limit the scope of scraping to a specific element and its children").value(json!("main")))
                .output(out("scrape_results", "AI Scraper Results", "scrape")),
            JigsawKind::Search => mk("JigsawStackAISearch", "AI Web Search", "Effortlessly search the Web and get access to high-quality results powered with AI.", "search")
                .input(InputSpec::new("query", "Query", InputKind::Query).with_input_types(&["Message"]).required().tool_mode().info("The search value. The maximum query character length is 400"))
                .input(InputSpec::bool("ai_overview", "AI Overview").value(json!(true)).info("Include AI powered overview in the search results"))
                .input(InputSpec::dropdown("safe_search", "Safe Search", &["moderate", "strict", "off"]).value(json!("off")).info("Enable safe search to filter out adult content"))
                .input(InputSpec::bool("spell_check", "Spell Check").value(json!(true)).info("Spell check the search query"))
                .output(out("search_results", "AI Search Results", "search"))
                .output(OutputDef::new("content_text", "Content Text", &["Message"]).method("get_content_text")),
            JigsawKind::FileRead => mk("JigsawStackFileRead", "File Read", "Read any previously uploaded file seamlessly from JigsawStack File Storage and use it in your AI applications.", "get")
                .input(InputSpec::str("key", "Key").required().tool_mode().info("The key used to retrieve the file from JigsawStack File Storage."))
                .output(out("file_path", "File Path", "read_and_save_file")),
            JigsawKind::FileUpload => mk("JigsawStackFileUpload", "File Upload", "Store any file seamlessly on JigsawStack File Storage and use it in your AI applications. Supports various file types including images, documents, and more.", "add")
                .input(InputSpec::file("file", "File", &["pdf", "png", "jpg", "jpeg", "mp4", "mp3", "txt", "docx", "xlsx"]).required().info("Upload file to be stored on JigsawStack File Storage."))
                .input(InputSpec::str("key", "Key").tool_mode().info("The key used to store the file on JigsawStack File Storage. If not provided, a unique key will be generated."))
                .input(InputSpec::bool("overwrite", "Overwrite Existing File").value(json!(true)).info("If true, will overwrite the existing file with the same key. If false, will return an error if the file already exists."))
                .input(InputSpec::bool("temp_public_url", "Return Temporary Public URL").value(json!(false)).tool_mode().info("If true, will return a temporary public URL which lasts for a limited time. If false, will return the file store key which can only be accessed by the owner."))
                .output(out("file_upload_result", "File Store Result", "upload_file")),
            JigsawKind::ImageGeneration => mk("JigsawStackImageGeneration", "Image Generation", "Generate an image based on the given text by employing AI models like Flux, Stable Diffusion, and other top models.", "image")
                .input(msg("prompt", "Prompt", "The text prompt to generate the image from. Must be between 1-5000 characters.").required().tool_mode())
                .input(msg("aspect_ratio", "Aspect Ratio", "The aspect ratio of the generated image. Must be one of the following: '1:1', '16:9', '21:9', '3:2', '2:3', '4:5', '5:4', '3:4', '4:3', '9:16', '9:21' Default is 1:1.").tool_mode())
                .input(msg("url", "URL", "A valid URL where the generated image will be sent."))
                .input(msg("file_store_key", "File Store Key", "The key used to store the image on Jigsawstack File Storage. Not required if url is specified.").tool_mode())
                .input(InputSpec::int("width", "Width").info("The width of the image. Must be between 256-1920 pixels."))
                .input(InputSpec::int("height", "Height").info("The height of the image. Must be between 256-1920 pixels."))
                .input(InputSpec::int("steps", "Steps").info("The number of denoising steps. Must be between 1-90. Higher values produce better quality images but take more time to generate."))
                .input(InputSpec::dropdown("output_format", "Output Format", &["png", "svg"]).value(json!("png")).info("The output format of the generated image. Must be one of the following values: png or svg"))
                .input(msg("negative_prompt", "Negative Prompt", "The text prompt to avoid in the generated image. Must be between 1-5000 characters.").tool_mode().advanced())
                .input(InputSpec::int("seed", "Seed").tool_mode().advanced().info("Makes generation deterministic. Using the same seed and set of parameters will produce identical image each time."))
                .input(InputSpec::int("guidance", "Guidance Scale").tool_mode().advanced().info("Higher guidance forces the model to better follow the prompt, but may result in lower quality output. Must be between 1-28."))
                .output(out("image_generation_results", "Image Generation Results", "generate_image")),
            JigsawKind::Nsfw => mk("JigsawStackNSFW", "NSFW Detection", "Detect if image/video contains NSFW content", "nsfw")
                .input(InputSpec::str("url", "URL").required().info("URL of the image or video to analyze"))
                .output(out("nsfw_result", "NSFW Analysis", "detect_nsfw")),
            JigsawKind::ObjectDetection => mk("JigsawStackObjectDetection", "Object Detection", "Perform object detection on images using JigsawStack's Object Detection Model, capable of image grounding, segmentation and computer use.", "od")
                .input(msg("prompts", "Prompts", "The prompts to ground the object detection model. You can pass a list of comma-separated prompts to extract different information from the image.").tool_mode())
                .input(msg("url", "URL", "The image URL. Not required if file_store_key is specified.").tool_mode())
                .input(msg("file_store_key", "File Store Key", "The key used to store the image on Jigsawstack File Storage. Not required if url is specified.").tool_mode())
                .input(InputSpec::bool("annotated_image", "Return Annotated Image").value(json!(true)).info("If true, will return an url for annotated image with detected objects."))
                .input(InputSpec::dropdown("features", "Features", &["object_detection", "gui"]).value(json!(["object_detection", "gui"])).info("Select the features to enable for object detection"))
                .input(InputSpec::dropdown("return_type", "Return Type", &["url", "base64"]).value(json!("url")).info("Select the return type for the object detection results such as masks or annotations."))
                .output(out("object_detection_results", "Object Detection results", "detect_objects")),
            JigsawKind::Sentiment => mk("JigsawStackSentiment", "Sentiment Analysis", "Analyze sentiment of text using JigsawStack AI", "sentiment")
                .input(msg("text", "Text", "Text to analyze for sentiment").required().tool_mode())
                .output(out("sentiment_data", "Sentiment Data", "analyze_sentiment"))
                .output(OutputDef::new("sentiment_text", "Sentiment Text", &["Message"]).method("get_sentiment_text")),
            JigsawKind::TextToSql => mk("JigsawStackTextToSQL", "Text to SQL", "Convert natural language to SQL queries using JigsawStack AI", "sql")
                .input(InputSpec::new("prompt", "Prompt", InputKind::Query).with_input_types(&["Message"]).required().tool_mode().info("Natural language description of the SQL query you want to generate"))
                .input(msg("sql_schema", "SQL Schema", "The database schema information. Can be a CREATE TABLE statement or schema description. Specifying this parameter improves SQL generation accuracy by applying database-specific syntax and optimizations.").tool_mode())
                .input(InputSpec::str("file_store_key", "File Store Key").tool_mode().info("The key used to store the database schema on Jigsawstack file Storage. Not required if sql_schema is specified."))
                .output(out("sql_query", "SQL Query", "generate_sql")),
            JigsawKind::Translate => mk("JigsawStackTextTranslate", "Text Translate", "Translate text from one language to another with support for multiple text formats.", "translate")
                .input(InputSpec::str("target_language", "Target Language").required().tool_mode().info("The language code of the target language to translate to. Language code is identified by a unique ISO 639-1 two-letter code"))
                .input(msg("text", "Text", "The text to translate. This can be a single string or a list of strings. If a list is provided, each string will be translated separately.").required().list().tool_mode())
                .output(out("translation_results", "Translation Results", "translation")),
            JigsawKind::Vocr => mk("JigsawStackVOCR", "VOCR", "Extract data from any document type in a consistent structure with fine-tuned vLLMs for the highest accuracy", "vocr")
                .input(msg("prompts", "Prompts", "The prompts used to describe the image. Default prompt is Describe the image in detail. You can pass a list of comma-separated prompts to extract different information from the image.").tool_mode())
                .input(InputSpec::str("url", "URL").tool_mode().info("The image or document url. Not required if file_store_key is specified."))
                .input(InputSpec::str("file_store_key", "File Store Key").tool_mode().info("The key used to store the image on Jigsawstack File Storage. Not required if url is specified."))
                .input(InputSpec::int("page_range_start", "Page Range").info("Page range start limit for the document. If not specified, all pages will be processed."))
                .input(InputSpec::int("page_range_end", "Page Range End").info("Page range end limit for the document. If not specified, all pages will be processed."))
                .output(out("vocr_results", "VOCR results", "vocr")),
        }
    }

    async fn run_output(&self, output: &str, ctx: &ComponentContext) -> Result<FlowValue, ComponentError> {
        self.run_kind(output, ctx).await
    }
}

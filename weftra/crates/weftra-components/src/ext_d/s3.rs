//! `s3bucketuploader`: upload file data or original files to an S3 bucket with SigV4 (`PutObject`; signing from
//! `nexura_connectors::connectors::s3::sigv4_headers`). The component has no region input: requests start at `us-east-1`
//! and follow S3's `x-amz-bucket-region` hint once. No AWS documentation page was opened.

use std::time::Duration;

use chrono::Utc;
use nexura_connectors::connectors::s3::sigv4_headers;
use nexura_core::http::{HttpRequest, Method};
use weftra_core::value::Data;
use weftra_core::{ComponentContext, ComponentError, ComponentRegistry, ComponentTemplate, FlowValue, InputSpec, OutputDef};
use serde_json::{json, Value};

use super::kit::*;
use crate::options::BuiltinOptions;
use crate::util::*;

const MAX_UPLOAD: usize = 64 * 1024 * 1024;

fn template() -> ComponentTemplate {
    tpl("s3bucketuploader", "S3 Bucket Uploader", "amazon", "Amazon", "Uploads files to S3 bucket.")
        .input(InputSpec::secret("aws_access_key_id", "AWS Access Key ID").required().info("AWS Access key ID."))
        .input(InputSpec::secret("aws_secret_access_key", "AWS Secret Key").required().info("AWS Secret Key."))
        .input(InputSpec::str("bucket_name", "Bucket Name").info("Enter the name of the bucket."))
        .input(dropdown("strategy", "Strategy for file upload", &["Store Data", "Store Original File"], "Store Data").info("Choose the strategy to upload the file. Store Data uploads the parsed text content of each file. Store Original File uploads the original file."))
        .input(InputSpec::handle("data_inputs", "Data Inputs", &["Data", "JSON", "DataFrame", "Table", "Message"]).list().required().info("The files to upload."))
        .input(InputSpec::str("s3_prefix", "S3 Prefix").advanced().info("Prefix for all files."))
        .input(InputSpec::bool("strip_path", "Strip Path").required().advanced().info("Removes path from file path."))
        .output(OutputDef::new("data", "Writes to AWS Bucket", DATA).method("process_files"))
}

/// The data items to upload: tables give their rows, `Data` with `source_files` gives those entries.
fn items(c: &ComponentContext) -> Result<Vec<Data>, ComponentError> {
    let mut out = Vec::new();
    let all: Vec<&FlowValue> = match c.input("data_inputs") {
        Some(FlowValue::List(l)) => l.iter().collect(),
        Some(v) => vec![v],
        None => vec![],
    };
    for v in all {
        match v {
            FlowValue::Table(t) => out.extend(t.to_data_list()),
            FlowValue::Data(d) => match d.data.get("source_files") {
                None => out.push(d.clone()),
                Some(Value::Array(a)) if !a.is_empty() => {
                    for f in a {
                        let Some(m) = f.as_object() else { return Err(ComponentError::build("Invalid Read File source_files entry.")) };
                        out.push(Data::from_map(m.clone()));
                    }
                }
                Some(_) => return Err(ComponentError::build("Invalid Read File source_files value.")),
            },
            FlowValue::Message(m) => out.push(Data::from_text(m.text.clone())),
            other => return Err(ComponentError::build(format!("Unsupported S3 upload input: {}", other.kind()))),
        }
    }
    Ok(out)
}

fn object_key(c: &ComponentContext, file_path: &str) -> Result<String, ComponentError> {
    let mut p = file_path.to_owned();
    if bool_or(c, "strip_path", false)? {
        p = std::path::Path::new(file_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    }
    if let Some(prefix) = opt(c, "s3_prefix")? {
        p = format!("{}/{}", prefix.trim_end_matches('/'), p.trim_start_matches('/'));
    }
    let key = p.trim_start_matches('/').to_owned();
    if key.is_empty() || key.split('/').any(|s| s == "..") {
        return Err(ComponentError::build("The object key is empty or contains '..'"));
    }
    Ok(key)
}

async fn put(o: &BuiltinOptions, c: &ComponentContext, access: &str, secret: &str, bucket: &str, key: &str, body: Vec<u8>) -> Result<(), ComponentError> {
    let mut region = "us-east-1".to_owned();
    for attempt in 0..2 {
        let url = format!("https://s3.{region}.amazonaws.com/{bucket}/{}", quote(key, "/"));
        let signed = sigv4_headers("PUT", &url, access, secret, &region, "s3", &body, Utc::now(), true, None).map_err(|e| ComponentError::build(e.to_string()))?;
        let mut req = HttpRequest::new(Method::Put, url).body(body.clone()).timeout(Some(Duration::from_secs(300)));
        for (k, v) in signed {
            if !k.eq_ignore_ascii_case("host") {
                req = req.header(k, v);
            }
        }
        let resp = send(o, c, req, &[access, secret]).await?;
        if resp.is_success() {
            return Ok(());
        }
        let hint = resp.header("x-amz-bucket-region").map(str::to_owned);
        let status = resp.status;
        let text = resp.text().await.unwrap_or_default();
        if attempt == 0 && matches!(status, 301 | 307 | 400) {
            if let Some(r) = hint.filter(|r| *r != region && !r.is_empty() && r.len() <= 32 && r.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')) {
                region = r;
                continue;
            }
        }
        return Err(ComponentError::build(format!("S3 upload failed (HTTP {status}): {}", scrub(&clip(&text, 300), &[access, secret]))));
    }
    Err(ComponentError::build("S3 upload failed"))
}

handler!(run, |o, c, _out| {
    let access = need_secret(c, "aws_access_key_id", "AWS Access Key ID")?;
    let secret = need_secret(c, "aws_secret_access_key", "AWS Secret Key")?;
    let bucket = need(c, "bucket_name", "Bucket Name")?;
    let b = bucket.as_bytes();
    if b.len() < 3 || b.len() > 63 || !b.iter().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'.' | b'-')) || !b[0].is_ascii_alphanumeric() || !b[b.len() - 1].is_ascii_alphanumeric() {
        return Err(ComponentError::build("The bucket name is not valid"));
    }
    let strategy = text_or(c, "strategy", "Store Data")?;
    if strategy != "Store Data" && strategy != "Store Original File" {
        return Err(ComponentError::build(format!("Invalid strategy: {strategy}")));
    }
    let mut uploaded = 0;
    for item in items(c)? {
        let path = item.data.get("file_path").map(jstr).filter(|p| !p.is_empty()).ok_or_else(|| ComponentError::build(if strategy == "Store Data" { "Store Data requires input to contain file_path and text." } else { "Store Original File requires input to contain file_path." }))?;
        let body = if strategy == "Store Data" {
            let text = item.data.get("text").filter(|t| !t.is_null()).ok_or_else(|| ComponentError::build("Store Data requires input to contain file_path and text."))?;
            jstr(text).into_bytes()
        } else {
            let p = o.resolve_user_path(c.user_id(), &path).await?;
            let meta = std::fs::metadata(&p).map_err(|e| ComponentError::build(format!("cannot read '{path}': {}", e.kind())))?;
            if meta.len() as usize > MAX_UPLOAD {
                return Err(ComponentError::build(format!("'{path}' is larger than the {} MiB upload limit", MAX_UPLOAD / 1024 / 1024)));
            }
            std::fs::read(&p).map_err(|e| ComponentError::build(format!("cannot read '{path}': {}", e.kind())))?
        };
        put(o, c, &access, &secret, &bucket, &object_key(c, &path)?, body).await?;
        uploaded += 1;
    }
    c.set_status(json!(format!("uploaded {uploaded} file(s)")));
    Ok(FlowValue::Null)
});

/// Register `s3bucketuploader`.
pub(crate) fn register(r: &mut ComponentRegistry, o: &BuiltinOptions) {
    r.register(Def::new(o, template(), run));
}

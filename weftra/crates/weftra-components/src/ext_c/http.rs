//! Small HTTP helpers shared by the S2 modules (`ext_b`, `ext_c` and `ext_d_media` include this file with `#[path]`):
//! one round trip with a redacted error, and a multipart/form-data body builder.

#![allow(dead_code)]

use nexura_core::http::{safe_error_snippet, HttpRequest};
use weftra_core::ComponentError;
use serde_json::Value;

use crate::options::BuiltinOptions;

/// Replace every secret in `s`.
pub(crate) fn scrub(s: &str, secrets: &[&str]) -> String {
    let mut out = s.to_owned();
    for sec in secrets.iter().filter(|s| !s.is_empty()) {
        out = out.replace(sec, "[redacted]");
    }
    out
}

/// Send `req` and return the body text. Failures carry `what`, the status and a redacted body snippet
/// (`secrets` are replaced), never a header.
pub(crate) async fn send_text(opts: &BuiltinOptions, what: &str, req: HttpRequest, secrets: &[&str]) -> Result<String, ComponentError> {
    let resp = opts.transport_or_default().send(req).await.map_err(|e| ComponentError::build(format!("{what}: {}", scrub(&e.to_string(), secrets))))?;
    let status = resp.status;
    let ok = resp.is_success();
    let body = resp.text().await.map_err(|e| ComponentError::build(format!("{what}: {}", scrub(&e.to_string(), secrets))))?;
    if !ok {
        return Err(ComponentError::build(format!("{what} failed with HTTP {status}: {}", safe_error_snippet(&body, secrets))));
    }
    Ok(body)
}

/// Send `req` and parse the body as JSON (an empty body is `Null`).
pub(crate) async fn send_json(opts: &BuiltinOptions, what: &str, req: HttpRequest, secrets: &[&str]) -> Result<Value, ComponentError> {
    let body = send_text(opts, what, req, secrets).await?;
    if body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&body).map_err(|e| ComponentError::build(format!("{what}: invalid JSON response: {e}")))
}

/// Read a user-supplied file input: ids and paths known to the host `FileStore` first, then a path below `file_root`.
pub(crate) async fn read_input_file(opts: &BuiltinOptions, ctx: &weftra_core::ComponentContext, raw: &str) -> Result<(String, Vec<u8>), ComponentError> {
    let path = opts.resolve_user_path(ctx.user_id(), raw).await?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".to_owned());
    let bytes = std::fs::read(&path).map_err(|e| ComponentError::build(format!("cannot read '{name}': {e}")))?;
    Ok((name, bytes))
}

/// Split a comma-separated list (blank entries dropped).
pub(crate) fn csv_list(s: &str) -> Vec<String> {
    s.split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_owned).collect()
}

/// A multipart/form-data body: `(content type header value, body)`.
pub(crate) fn multipart(fields: &[(&str, &str)], files: &[(&str, &str, Vec<u8>)]) -> (String, Vec<u8>) {
    let boundary = format!("----nexura{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    for (k, name, data) in files {
        let name = name.replace('"', "_");
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"; filename=\"{name}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

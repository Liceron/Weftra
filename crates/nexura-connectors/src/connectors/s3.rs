//! S3-compatible object storage (AWS S3, MinIO, R2) with SigV4, path-style addressing.
//!
//! Docs: <https://docs.aws.amazon.com/AmazonS3/latest/API/sig-v4-header-based-auth.html>.
//! The credential is `access_key_id:secret_access_key`. The signing key derivation is reused
//! from `nexura_bedrock::sigv4::signing_key`; the canonical request is built here because S3
//! signs the path *as sent* (single encoding, no dot-segment normalisation) whereas the Bedrock
//! signer's `canonical_uri` double-encodes for non-S3 services. Only `host`, `x-amz-date` and
//! `x-amz-content-sha256` are signed.

use async_trait::async_trait;
use base64::Engine;
use chrono::{DateTime, TimeZone, Utc};
use hmac::{Hmac, Mac};
use nexura_core::http::Method;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

use crate::connector::{Call, Connector, EffectClass, OpDef};
use crate::error::{ConnectorError, Result};
use crate::http::{quote_segment, result_data, ConnectorHttp, HttpResult, Req};
use crate::pagination::pick_cursor;
use crate::params::{Field, ParamSpec, Params};

/// Upload cap in bytes.
pub const MAX_UPLOAD_BYTES: usize = 5_000_000;
const BUCKET_RE: &str = r"^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$";

fn hmac_hex(key: &[u8], msg: &str) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("hmac key");
    m.update(msg.as_bytes());
    hex::encode(m.finalize().into_bytes())
}

/// Headers (`x-amz-date`, `x-amz-content-sha256`, `authorization`) that sign this request;
/// `host` is signed but not returned (the HTTP client sets it).
#[allow(clippy::too_many_arguments)]
pub fn sigv4_headers(
    method: &str,
    url: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
    service: &str,
    payload: &[u8],
    now: DateTime<Utc>,
    include_content_sha: bool,
    query: Option<&str>,
) -> Result<Vec<(String, String)>> {
    let parsed = Url::parse(url).map_err(|_| ConnectorError::invalid_config("S3 URL is malformed"))?;
    let host = match (parsed.host_str(), parsed.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => return Err(ConnectorError::invalid_config("S3 URL has no host")),
    };
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let day = &amz_date[..8];
    let payload_hash = hex::encode(Sha256::digest(payload));
    let mut headers: Vec<(String, String)> = vec![("host".into(), host), ("x-amz-date".into(), amz_date.clone())];
    if include_content_sha {
        headers.push(("x-amz-content-sha256".into(), payload_hash.clone()));
    }
    headers.sort();
    let signed = headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let path = if parsed.path().is_empty() { "/" } else { parsed.path() };
    let canonical_query = query.map(str::to_string).unwrap_or_else(|| parsed.query().unwrap_or("").to_string());
    let canonical = format!("{method}\n{path}\n{canonical_query}\n{canonical_headers}\n{signed}\n{payload_hash}");
    let scope = format!("{day}/{region}/{service}/aws4_request");
    let to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}", hex::encode(Sha256::digest(canonical.as_bytes())));
    let key = nexura_bedrock::sigv4::signing_key(secret_key, day, region, service);
    let signature = hmac_hex(&key, &to_sign);
    let mut out: Vec<(String, String)> = headers.into_iter().filter(|(k, _)| k != "host").collect();
    out.push(("authorization".into(), format!("AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed}, Signature={signature}")));
    Ok(out)
}

fn object_path(bucket: &str, key: &str) -> Result<String> {
    if key.split('/').any(|s| s == "..") {
        return Err(ConnectorError::invalid_params("object key must not contain '..' segments"));
    }
    Ok(format!("/{bucket}/{}", key.split('/').map(quote_segment).collect::<Vec<_>>().join("/")))
}

fn canonical_query(params: &[(&str, String)]) -> String {
    let mut p: Vec<(String, String)> = params.iter().map(|(k, v)| (quote_segment(k), quote_segment(v))).collect();
    p.sort();
    p.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(end) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let ent = &tail[1..end];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            e if e.starts_with("#x") => out.extend(u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32)),
            e if e.starts_with('#') => out.extend(e[1..].parse::<u32>().ok().and_then(char::from_u32)),
            _ => out.push_str(&tail[..=end]),
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

fn tag_text(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&format!("</{tag}>"))? + start;
    Some(unescape(&xml[start..end]))
}

/// A parsed ListObjectsV2 page.
struct Listing {
    objects: Vec<Value>,
    truncated: bool,
    token: Option<String>,
}

fn parse_listing(body: &[u8]) -> Result<Listing> {
    let bad = || ConnectorError::upstream("upstream returned invalid XML");
    let xml = std::str::from_utf8(body).map_err(|_| bad())?;
    if !xml.contains("<ListBucketResult") || !xml.contains("</ListBucketResult>") {
        return Err(bad());
    }
    let mut objects = Vec::new();
    let mut top = String::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<Contents>") {
        top.push_str(&rest[..i]);
        let j = rest[i..].find("</Contents>").ok_or_else(bad)? + i;
        let block = &rest[i..j];
        objects.push(json!({
            "key": tag_text(block, "Key").unwrap_or_default(),
            "size": tag_text(block, "Size").unwrap_or_else(|| "0".into()).trim().parse::<i64>().map_err(|_| bad())?,
            "etag": tag_text(block, "ETag").unwrap_or_default(),
        }));
        rest = &rest[j + "</Contents>".len()..];
    }
    top.push_str(rest);
    let truncated = tag_text(&top, "IsTruncated").unwrap_or_else(|| "false".into()).eq_ignore_ascii_case("true");
    Ok(Listing { objects, truncated, token: tag_text(&top, "NextContinuationToken").filter(|t| !t.is_empty()) })
}

/// S3 connector.
pub struct S3Connector {
    ops: Vec<OpDef>,
}

impl Default for S3Connector {
    fn default() -> Self {
        Self::new()
    }
}

fn object_ref() -> Vec<Field> {
    vec![Field::string("bucket").pattern(BUCKET_RE).required(), Field::string("key").range(1, 1024).required()]
}

impl S3Connector {
    /// Build the connector.
    pub fn new() -> Self {
        let mut put = object_ref();
        put.push(Field::string("text"));
        put.push(Field::string("content_base64"));
        put.push(Field::string("content_type").max(100).default(json!("application/octet-stream")));
        Self {
            ops: vec![
                OpDef::read(
                    "list_objects",
                    "List objects (ListObjectsV2)",
                    ParamSpec::new(vec![
                        Field::string("bucket").pattern(BUCKET_RE).required(),
                        Field::string("prefix").max(1024).default(json!("")),
                        Field::integer("max_keys").range(1, 1000).default(json!(100)),
                        Field::string("continuation_token").max(1024),
                        Field::string("cursor").max(1024),
                    ]),
                ),
                OpDef::read("get_object", "Download an object (base64)", ParamSpec::new(object_ref())),
                OpDef::write("put_object", "Upload an object (text or base64, at most 5 MB)", ParamSpec::new(put)).effect(EffectClass::Idempotent),
                OpDef::write("delete_object", "Delete an object", ParamSpec::new(object_ref())).effect(EffectClass::Idempotent),
            ],
        }
    }

    fn prepare(call: &mut Call) -> Result<(String, String, String, String)> {
        let (access, secret) = match call.secret.split_once(':') {
            Some((a, s)) if !a.is_empty() && !s.is_empty() => (a.to_string(), s.to_string()),
            _ => return Err(ConnectorError::missing_credential("credential must be 'access_key_id:secret_access_key'")),
        };
        let region = call.cfg.extra_str("region").filter(|r| !r.is_empty()).unwrap_or("us-east-1").to_string();
        if region.is_empty() || region.len() > 32 || !region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
            return Err(ConnectorError::invalid_config("config 'region' is not a valid region name"));
        }
        let base = match call.cfg.base_url.as_deref().filter(|u| !u.is_empty()) {
            Some(o) => {
                call.http.check_base_url(o)?;
                o.to_string()
            }
            None => format!("https://s3.{region}.amazonaws.com"),
        };
        call.http.base_origin = Some(base.clone());
        Ok((access, secret, region, base.trim_end_matches('/').to_string()))
    }

    async fn send(call: &mut Call, method: Method, path: &str, query: &[(&str, String)], body: Vec<u8>, extra: Vec<(String, String)>, write: bool) -> Result<HttpResult> {
        let (access, secret, region, base) = Self::prepare(call)?;
        let cq = canonical_query(query);
        let url = format!("{base}{path}{}", if cq.is_empty() { String::new() } else { format!("?{cq}") });
        let now = Utc.timestamp_opt(call.http.now() as i64, 0).single().unwrap_or_else(Utc::now);
        let signed = sigv4_headers(method.as_str(), &url, &access, &secret, &region, "s3", &body, now, true, Some(&cq))?;
        let mut req = Req::new(method, url);
        req.headers = extra;
        req.headers.extend(signed);
        if !body.is_empty() {
            req.content = Some(body);
        }
        req.write = write;
        let http: &mut ConnectorHttp = &mut call.http;
        http.request(req).await
    }

    async fn list(p: &Params, call: &mut Call) -> Result<Value> {
        let mut objects: Vec<Value> = Vec::new();
        let mut token = pick_cursor(p.str("cursor"), p.str("continuation_token"), "continuation_token")?;
        for _ in 0..call.max_pages() {
            let mut q: Vec<(&str, String)> = vec![
                ("list-type", "2".into()),
                ("max-keys", p.int_or("max_keys", 100).clamp(1, 1000).to_string()),
                ("prefix", p.str("prefix").unwrap_or("").to_string()),
            ];
            if let Some(t) = &token {
                q.push(("continuation-token", t.clone()));
            }
            let resp = Self::send(call, Method::Get, &format!("/{}", p.req_str("bucket")?), &q, vec![], vec![], false).await?;
            let page = parse_listing(&resp.body)?;
            objects.extend(page.objects);
            token = if page.truncated { page.token } else { None };
            if token.is_none() {
                break;
            }
        }
        let truncated = token.is_some();
        Ok(result_data(json!(objects), token, truncated))
    }
}

#[async_trait]
impl Connector for S3Connector {
    fn module_id(&self) -> &str {
        "nexura.connectors.s3"
    }
    fn title(&self) -> &str {
        "S3-compatible storage"
    }
    fn description(&self) -> &str {
        "S3-compatible object storage with SigV4. Credential 'access_key_id:secret_access_key'; config 'region' and optional 'base_url' (MinIO, R2)."
    }
    fn credential_type(&self) -> &str {
        "s3_access_key"
    }
    fn ops(&self) -> &[OpDef] {
        &self.ops
    }
    fn sends_idempotency_key(&self) -> bool {
        false
    }

    async fn run(&self, op: &OpDef, p: Params, call: &mut Call) -> Result<Value> {
        if op.name == "list_objects" {
            return Self::list(&p, call).await;
        }
        let path = object_path(p.req_str("bucket")?, p.req_str("key")?)?;
        match op.name {
            "get_object" => {
                let r = Self::send(call, Method::Get, &path, &[], vec![], vec![], false).await?;
                Ok(result_data(
                    json!({"size_bytes": r.body.len(), "etag": r.header("etag"), "content_base64": base64::engine::general_purpose::STANDARD.encode(&r.body)}),
                    None,
                    false,
                ))
            }
            "put_object" => {
                if p.str("text").is_some() == p.str("content_base64").is_some() {
                    return Err(ConnectorError::invalid_params("provide exactly one of text or content_base64"));
                }
                let data = match p.str("text") {
                    Some(t) => t.as_bytes().to_vec(),
                    None => base64::engine::general_purpose::STANDARD
                        .decode(p.str("content_base64").unwrap_or(""))
                        .map_err(|_| ConnectorError::invalid_params("content_base64 is not valid base64"))?,
                };
                let limit = (call.cfg.extra.get("max_upload_bytes").and_then(Value::as_u64).filter(|v| *v > 0).unwrap_or(MAX_UPLOAD_BYTES as u64) as usize).min(MAX_UPLOAD_BYTES);
                if data.len() > limit {
                    return Err(ConnectorError::invalid_params(format!("object larger than the {limit} byte upload cap")));
                }
                let n = data.len();
                let ct = p.str("content_type").unwrap_or("application/octet-stream").to_string();
                let r = Self::send(call, Method::Put, &path, &[], data, vec![("Content-Type".into(), ct)], true).await?;
                Ok(result_data(json!({"etag": r.header("etag"), "size_bytes": n}), None, false))
            }
            _ => {
                let r = Self::send(call, Method::Delete, &path, &[], vec![], vec![], true).await?;
                Ok(result_data(json!({"deleted": true, "status_code": r.status}), None, false))
            }
        }
    }
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn xml_listing_parses_entities_and_pagination() {
        let xml = br#"<?xml version="1.0"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>b</Name><IsTruncated>true</IsTruncated><NextContinuationToken>tok&amp;1</NextContinuationToken><Contents><Key>a &amp; b.txt</Key><Size>12</Size><ETag>&quot;abc&quot;</ETag></Contents><Contents><Key>c</Key><Size>0</Size><ETag>"d"</ETag></Contents></ListBucketResult>"#;
        let l = parse_listing(xml).unwrap();
        assert_eq!(l.objects.len(), 2);
        assert_eq!(l.objects[0]["key"], "a & b.txt");
        assert_eq!(l.objects[0]["etag"], "\"abc\"");
        assert!(l.truncated);
        assert_eq!(l.token.as_deref(), Some("tok&1"));
        assert!(parse_listing(b"not xml").is_err());
    }

    #[test]
    fn object_paths_are_single_encoded() {
        assert_eq!(object_path("bkt", "a b/c+d.txt").unwrap(), "/bkt/a%20b/c%2Bd.txt");
        assert!(object_path("bkt", "a/../b").is_err());
    }
}

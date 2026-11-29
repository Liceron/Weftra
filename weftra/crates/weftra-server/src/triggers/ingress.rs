//! Verification of an unauthenticated inbound webhook delivery (Langflow
//! `services/triggers/ingress/verifiers.py`, `verify_webhook`), from the raw body bytes.
//!
//! Accepted signature schemes, both HMAC-SHA256 with the trigger's own rotatable secret:
//! * Langflow's: `X-Langflow-Signature: v1=<hex>` over `v1:{timestamp}:{body}` with
//!   `X-Langflow-Timestamp` (unix seconds) no more than 300 s away from the server clock;
//! * spec 10's: `X-Signature: sha256=<hex>` over the body alone (no timestamp, so no replay window: the
//!   ledger's dedupe still collapses an identical redelivery).
//!
//! A delivery without a valid signature, or for a trigger without a secret, is refused: the ingress
//! address and the secret are minted together, so every reachable trigger has one.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

/// Allowed clock skew of `X-Langflow-Timestamp`.
pub const SIGNATURE_TOLERANCE_SECS: i64 = 300;
/// Largest accepted body.
pub const MAX_BODY_BYTES: usize = 1_048_576;
/// Longest ledger dedupe key.
const DEDUPE_KEY_MAX: usize = 255;

/// Why a delivery was refused (logged, never returned: every refusal is the same 404).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// No signature header.
    MissingSignature,
    /// The trigger has no (readable) signing secret.
    MissingSecret,
    /// Timestamp missing, unparsable or outside the tolerance.
    StaleTimestamp,
    /// Signature mismatch.
    BadSignature,
    /// The body is not a JSON object.
    BadPayload,
}

impl Rejection {
    /// Audit word (Langflow's reason vocabulary).
    pub fn reason(self) -> &'static str {
        match self {
            Rejection::MissingSignature => "missing_signature",
            Rejection::MissingSecret => "missing_secret",
            Rejection::StaleTimestamp => "stale_timestamp",
            Rejection::BadSignature => "bad_signature",
            Rejection::BadPayload => "bad_payload",
        }
    }
}

/// A verified delivery.
#[derive(Debug, Clone, PartialEq)]
pub struct Verified {
    /// The JSON object body.
    pub payload: serde_json::Map<String, serde_json::Value>,
    /// Ledger dedupe key (`ingress:webhook:<suffix>`).
    pub dedupe_key: String,
}

fn mac_of(secret: &str, parts: &[&[u8]]) -> Option<Hmac<Sha256>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).ok()?;
    for p in parts {
        mac.update(p);
    }
    Some(mac)
}

/// Constant-time check of a `<prefix>=<hex>` header value.
fn verify_mac(secret: &str, parts: &[&[u8]], header: &str, prefix: &str) -> bool {
    let Some(hex_sig) = header.trim().strip_prefix(prefix).and_then(|s| s.strip_prefix('=')) else { return false };
    let Ok(sig) = hex::decode(hex_sig.trim()) else { return false };
    mac_of(secret, parts).is_some_and(|m| m.verify_slice(&sig).is_ok())
}

fn sha_hex(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    hex::encode(h.finalize())
}

/// `ingress:webhook:<suffix>`, hashed when it would exceed 255 characters.
pub fn dedupe_key(suffix: &str) -> String {
    let key = format!("ingress:webhook:{suffix}");
    if key.len() <= DEDUPE_KEY_MAX {
        return key;
    }
    format!("ingress:webhook:{}", sha_hex(&[key.as_bytes()]))
}

/// The `X-Langflow-Signature` header of a body (callers and tests sign with the shared code).
pub fn sign_webhook_payload(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let base = format!("v1:{timestamp}:");
    let mac = mac_of(secret, &[base.as_bytes(), body]).map(|m| hex::encode(m.finalize().into_bytes())).unwrap_or_default();
    format!("v1={mac}")
}

/// The `X-Signature` header of a body.
pub fn sign_body(secret: &str, body: &[u8]) -> String {
    let mac = mac_of(secret, &[body]).map(|m| hex::encode(m.finalize().into_bytes())).unwrap_or_default();
    format!("sha256={mac}")
}

/// Verify a delivery. `header` looks a header up case-insensitively; `now` is unix seconds.
pub fn verify(secret: Option<&str>, header: impl Fn(&str) -> Option<String>, body: &[u8], now: i64) -> Result<Verified, Rejection> {
    let suffix = if let Some(sig) = header("x-langflow-signature") {
        let raw = header("x-langflow-timestamp").ok_or(Rejection::MissingSignature)?;
        let ts = raw.trim().parse::<f64>().ok().filter(|t| t.is_finite()).ok_or(Rejection::StaleTimestamp)? as i64;
        if (now - ts).abs() > SIGNATURE_TOLERANCE_SECS {
            return Err(Rejection::StaleTimestamp);
        }
        let secret = secret.filter(|s| !s.is_empty()).ok_or(Rejection::MissingSecret)?;
        let base = format!("v1:{ts}:");
        if !verify_mac(secret, &[base.as_bytes(), body], &sig, "v1") {
            return Err(Rejection::BadSignature);
        }
        sha_hex(&[format!("{ts}:").as_bytes(), body])[..32].to_owned()
    } else if let Some(sig) = header("x-signature") {
        let secret = secret.filter(|s| !s.is_empty()).ok_or(Rejection::MissingSecret)?;
        if !verify_mac(secret, &[body], &sig, "sha256") {
            return Err(Rejection::BadSignature);
        }
        sha_hex(&[body])[..32].to_owned()
    } else {
        return Err(Rejection::MissingSignature);
    };
    let text = if body.iter().all(u8::is_ascii_whitespace) { &b"{}"[..] } else { body };
    let payload = match serde_json::from_slice::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(m)) => m,
        _ => return Err(Rejection::BadPayload),
    };
    // a caller-supplied idempotency key wins over the body digest
    let suffix = match header("idempotency-key").map(|k| k.trim().to_owned()).filter(|k| !k.is_empty()) {
        Some(k) => format!("idem:{k}"),
        None => suffix,
    };
    Ok(Verified { payload, dedupe_key: dedupe_key(&suffix) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn hdr(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_ascii_lowercase(), (*v).to_owned())).collect();
        move |k: &str| m.get(k).cloned()
    }

    const NOW: i64 = 1_710_072_000;

    #[test]
    fn langflow_signature_ok_bad_stale_missing() {
        let body = br#"{"a": 1}"#;
        let sig = sign_webhook_payload("s3cret", NOW, body);
        let ts = NOW.to_string();
        let v = verify(Some("s3cret"), hdr(&[("X-Langflow-Signature", &sig), ("X-Langflow-Timestamp", &ts)]), body, NOW + 10).unwrap();
        assert_eq!(v.payload["a"], 1);
        assert!(v.dedupe_key.starts_with("ingress:webhook:") && v.dedupe_key.len() == "ingress:webhook:".len() + 32);
        assert_eq!(verify(Some("other"), hdr(&[("X-Langflow-Signature", &sig), ("X-Langflow-Timestamp", &ts)]), body, NOW), Err(Rejection::BadSignature));
        assert_eq!(verify(Some("s3cret"), hdr(&[("X-Langflow-Signature", &sig), ("X-Langflow-Timestamp", &ts)]), b"{\"a\": 2}", NOW), Err(Rejection::BadSignature));
        assert_eq!(verify(Some("s3cret"), hdr(&[("X-Langflow-Signature", &sig), ("X-Langflow-Timestamp", &ts)]), body, NOW + 301), Err(Rejection::StaleTimestamp));
        assert_eq!(verify(Some("s3cret"), hdr(&[("X-Langflow-Signature", &sig)]), body, NOW), Err(Rejection::MissingSignature));
        assert_eq!(verify(Some("s3cret"), hdr(&[]), body, NOW), Err(Rejection::MissingSignature));
        assert_eq!(verify(None, hdr(&[("X-Langflow-Signature", &sig), ("X-Langflow-Timestamp", &ts)]), body, NOW), Err(Rejection::MissingSecret));
        assert_eq!(verify(Some("s3cret"), hdr(&[("X-Langflow-Signature", "v1=zz"), ("X-Langflow-Timestamp", &ts)]), body, NOW), Err(Rejection::BadSignature));
    }

    #[test]
    fn body_signature_and_dedupe_keys() {
        let body = br#"{"order": 7}"#;
        let sig = sign_body("k", body);
        let a = verify(Some("k"), hdr(&[("X-Signature", &sig)]), body, NOW).unwrap();
        let b = verify(Some("k"), hdr(&[("X-Signature", &sig)]), body, NOW + 1000).unwrap();
        assert_eq!(a.dedupe_key, b.dedupe_key, "same body, same key");
        let c = verify(Some("k"), hdr(&[("X-Signature", &sig), ("Idempotency-Key", "order-7")]), body, NOW).unwrap();
        assert_eq!(c.dedupe_key, "ingress:webhook:idem:order-7");
        assert_eq!(verify(Some("k"), hdr(&[("X-Signature", "sha256=00")]), body, NOW), Err(Rejection::BadSignature));
        let arr = sign_body("k", b"[1]");
        assert_eq!(verify(Some("k"), hdr(&[("X-Signature", &arr)]), b"[1]", NOW), Err(Rejection::BadPayload));
        assert_eq!(verify(Some("k"), hdr(&[("X-Signature", &sign_body("k", b""))]), b"", NOW).unwrap().payload.len(), 0, "empty body = {{}}");
        assert_eq!(dedupe_key(&"x".repeat(300)).len(), "ingress:webhook:".len() + 64);
    }
}

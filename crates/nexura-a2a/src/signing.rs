//! Signed agent cards (spec section 8.4): detached JWS (RFC 7515) over the RFC 8785 (JCS)
//! canonical form of the card, using Ed25519 (`alg: "EdDSA"`).
//!
//! The signed payload is the card without `signatures`, with default-valued (empty string, list
//! or object) members removed, serialized with JCS. The signature entry carries the protected
//! header and the signature; the payload is rebuilt by the verifier. Keys come only from the
//! caller (a trust store keyed by `kid`); `jku` URLs in a card are never fetched. ES256, ES384,
//! RS256 and PS256 are not implemented (only EdDSA).
//!
//! The canonicalization is the same one Nexura's Python `a2a/signing.py` uses, so cards signed
//! by either side verify on the other.

use std::collections::BTreeMap;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde_json::{json, Value};

use crate::card::{AgentCard, AgentCardSignature};
use crate::protocol::A2aError;

/// Algorithms this crate can sign and verify.
pub const DEFAULT_ALGORITHMS: &[&str] = &["EdDSA"];
const MAX_DEPTH: usize = 64;

/// Trusted public keys by `kid`.
pub type TrustedKeys = BTreeMap<String, VerifyingKey>;

fn sig_err(msg: &str) -> A2aError {
    A2aError::invalid_agent_response(msg)
}

fn jcs_number(n: &serde_json::Number) -> Result<String, A2aError> {
    if let Some(i) = n.as_i64() {
        return Ok(i.to_string());
    }
    if let Some(u) = n.as_u64() {
        return Ok(u.to_string());
    }
    let f = n.as_f64().ok_or_else(|| A2aError::internal("number is not finite"))?;
    if !f.is_finite() {
        return Err(A2aError::internal("JSON has no NaN or Infinity."));
    }
    if f == 0.0 {
        return Ok("0".into());
    }
    // ECMAScript Number::toString on the shortest round-trip digits.
    let sci = format!("{:e}", f.abs());
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n10: i32 = exp.parse::<i32>().unwrap_or(0) + 1;
    let sign = if f < 0.0 { "-" } else { "" };
    let body = if k <= n10 && n10 <= 21 {
        format!("{digits}{}", "0".repeat((n10 - k) as usize))
    } else if 0 < n10 && n10 <= 21 {
        format!("{}.{}", &digits[..n10 as usize], &digits[n10 as usize..])
    } else if -6 < n10 && n10 <= 0 {
        format!("0.{}{digits}", "0".repeat((-n10) as usize))
    } else {
        let e = n10 - 1;
        let es = if e < 0 { format!("-{}", -e) } else { format!("+{e}") };
        if k == 1 { format!("{digits}e{es}") } else { format!("{}.{}e{es}", &digits[..1], &digits[1..]) }
    };
    Ok(format!("{sign}{body}"))
}

fn jcs_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn jcs_into(v: &Value, depth: usize, out: &mut String) -> Result<(), A2aError> {
    if depth > MAX_DEPTH {
        return Err(A2aError::internal("JSON nesting is too deep to canonicalize."));
    }
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&jcs_number(n)?),
        Value::String(s) => jcs_string(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                jcs_into(x, depth + 1, out)?;
            }
            out.push(']');
        }
        Value::Object(m) => {
            // RFC 8785 section 3.2.3: sort by UTF-16 code units.
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                jcs_string(k, out);
                out.push(':');
                jcs_into(&m[k], depth + 1, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// RFC 8785 canonical text of a JSON value. Integers outside i64/u64 are not representable.
pub fn canonicalize(v: &Value) -> Result<String, A2aError> {
    let mut out = String::new();
    jcs_into(v, 0, &mut out)?;
    Ok(out)
}

fn drop_empty(v: &Value) -> Option<Value> {
    match v {
        Value::Object(m) => {
            let cleaned: serde_json::Map<String, Value> = m.iter().filter_map(|(k, x)| drop_empty(x).map(|c| (k.clone(), c))).collect();
            if cleaned.is_empty() { None } else { Some(Value::Object(cleaned)) }
        }
        Value::Array(a) => {
            let items: Vec<Value> = a.iter().filter_map(drop_empty).collect();
            if items.is_empty() { None } else { Some(Value::Array(items)) }
        }
        Value::String(s) if s.is_empty() => None,
        other => Some(other.clone()),
    }
}

/// The bytes a card signature covers: the card minus `signatures`, empty members dropped, JCS.
pub fn canonical_card_payload(card: &Value) -> Result<Vec<u8>, A2aError> {
    let mut body = card.as_object().cloned().ok_or_else(|| sig_err("The agent card is not an object."))?;
    body.remove("signatures");
    let cleaned = drop_empty(&Value::Object(body)).unwrap_or_else(|| json!({}));
    Ok(canonicalize(&cleaned)?.into_bytes())
}

fn b64(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

/// Sign a card given as JSON; returns a copy with one more entry in `signatures`.
pub fn sign_card_value(card: &Value, key: &SigningKey, kid: &str, jku: Option<&str>) -> Result<Value, A2aError> {
    if kid.is_empty() {
        return Err(A2aError::invalid_params("A signing key id (kid) is required."));
    }
    let mut header = json!({"alg": "EdDSA", "typ": "JOSE", "kid": kid});
    if let Some(j) = jku {
        header["jku"] = j.into();
    }
    let protected = b64(serde_json::to_string(&header).map_err(|e| A2aError::internal(e.to_string()))?.as_bytes());
    let input = format!("{protected}.{}", b64(&canonical_card_payload(card)?));
    let signature = b64(&key.sign(input.as_bytes()).to_bytes());
    let mut out = card.clone();
    let obj = out.as_object_mut().ok_or_else(|| sig_err("The agent card is not an object."))?;
    let mut sigs = match obj.remove("signatures") {
        Some(Value::Array(a)) => a,
        _ => vec![],
    };
    sigs.push(json!({"protected": protected, "signature": signature}));
    obj.insert("signatures".into(), Value::Array(sigs));
    Ok(out)
}

/// Sign a typed card.
pub fn sign_agent_card(card: &AgentCard, key: &SigningKey, kid: &str, jku: Option<&str>) -> Result<AgentCard, A2aError> {
    let v = serde_json::to_value(card).map_err(|e| A2aError::internal(e.to_string()))?;
    let signed = sign_card_value(&v, key, kid, jku)?;
    serde_json::from_value(signed).map_err(|e| A2aError::internal(e.to_string()))
}

/// An Ed25519 public key from a JWK (`kty: OKP`, `crv: Ed25519`, `x`).
pub fn public_key_from_jwk(jwk: &Value) -> Result<VerifyingKey, A2aError> {
    if jwk.get("kty").and_then(Value::as_str) != Some("OKP") || jwk.get("crv").and_then(Value::as_str) != Some("Ed25519") {
        return Err(A2aError::invalid_params("Unsupported JWK: only OKP Ed25519 keys are supported."));
    }
    let x = jwk.get("x").and_then(Value::as_str).ok_or_else(|| A2aError::invalid_params("Invalid JWK: missing x."))?;
    let bytes = URL_SAFE_NO_PAD.decode(x.trim_end_matches('=')).map_err(|_| A2aError::invalid_params("Invalid JWK: x is not base64url."))?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| A2aError::invalid_params("Invalid JWK: x must be 32 bytes."))?;
    VerifyingKey::from_bytes(&arr).map_err(|_| A2aError::invalid_params("Invalid JWK: not a valid Ed25519 key."))
}

/// Check that at least one signature verifies with a trusted key; returns its `kid`.
///
/// A signature whose `kid` is not trusted, whose `alg` is not in `algorithms`, or that carries
/// `crit` header parameters is skipped. Fails with `-32006` when the card is unsigned or nothing
/// verifies.
pub fn verify_agent_card(card: &Value, trusted: &TrustedKeys, algorithms: &[String]) -> Result<String, A2aError> {
    let sigs = match card.get("signatures") {
        Some(Value::Array(a)) if !a.is_empty() => a,
        _ => return Err(sig_err("The agent card is not signed.")),
    };
    let payload = b64(&canonical_card_payload(card)?);
    for entry in sigs {
        let Ok(sig) = serde_json::from_value::<AgentCardSignature>(entry.clone()) else { continue };
        let Ok(header_bytes) = URL_SAFE_NO_PAD.decode(sig.protected.trim_end_matches('=')) else { continue };
        let Ok(header) = serde_json::from_slice::<Value>(&header_bytes) else { continue };
        let Some(h) = header.as_object() else { continue };
        if h.contains_key("crit") {
            continue;
        }
        let (Some(kid), Some(alg)) = (h.get("kid").and_then(Value::as_str), h.get("alg").and_then(Value::as_str)) else { continue };
        if alg != "EdDSA" || !algorithms.iter().any(|a| a == alg) {
            continue;
        }
        let Some(key) = trusted.get(kid) else { continue };
        let Ok(sig_bytes) = URL_SAFE_NO_PAD.decode(sig.signature.trim_end_matches('=')) else { continue };
        let Ok(signature) = Signature::from_slice(&sig_bytes) else { continue };
        if key.verify(format!("{}.{payload}", sig.protected).as_bytes(), &signature).is_ok() {
            return Ok(kid.to_string());
        }
    }
    Err(sig_err("No signature on the agent card verifies with a trusted key."))
}

/// Default accepted algorithms as owned strings.
pub fn default_algorithms() -> Vec<String> {
    DEFAULT_ALGORITHMS.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jcs_rfc8785_vectors() {
        let v: Value = serde_json::from_str(r#"{"b":1,"a":[3.0,1e21,1.5e-7,0.000001,-0.0,100,1e30,"é\u0001"],"\u20ac":true,"\r":null}"#).unwrap();
        assert_eq!(canonicalize(&v).unwrap(), "{\"\\r\":null,\"a\":[3,1e+21,1.5e-7,0.000001,0,100,1e+30,\"é\\u0001\"],\"b\":1,\"€\":true}");
        let v: Value = serde_json::from_str(r#"{"x":0.1,"y":123456789.125,"z":4.35}"#).unwrap();
        assert_eq!(canonicalize(&v).unwrap(), r#"{"x":0.1,"y":123456789.125,"z":4.35}"#);
    }

    #[test]
    fn keys_sort_by_utf16_units() {
        // U+10000 encodes as D800 DC00 and sorts before U+FFFF in UTF-16.
        let v: Value = serde_json::from_str("{\"\u{ffff}\":1,\"\u{10000}\":2}").unwrap();
        assert_eq!(canonicalize(&v).unwrap(), "{\"\u{10000}\":2,\"\u{ffff}\":1}");
    }

    #[test]
    fn empty_members_are_dropped() {
        let card = json!({"name": "a", "description": "", "skills": [], "capabilities": {"streaming": false}, "x": {"y": {}}});
        assert_eq!(String::from_utf8(canonical_card_payload(&card).unwrap()).unwrap(), r#"{"capabilities":{"streaming":false},"name":"a"}"#);
    }
}

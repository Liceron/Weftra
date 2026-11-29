//! HS256 session tokens with Langflow's claim set: access `{sub, type: "access", session_version, exp}`,
//! refresh `{sub, type: "refresh", jti, sid, session_version, exp}`. The algorithm is pinned and the
//! `type` claim is checked, so a refresh token is never accepted as an access token (or the reverse).

use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

/// Token kind (`type` claim).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenType {
    /// Short-lived bearer token.
    Access,
    /// Long-lived token that only `/refresh` accepts.
    Refresh,
}

impl TokenType {
    fn as_str(self) -> &'static str {
        match self {
            TokenType::Access => "access",
            TokenType::Refresh => "refresh",
        }
    }
}

/// Claims of both token kinds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claims {
    /// User id.
    pub sub: String,
    /// `access` or `refresh`.
    #[serde(rename = "type")]
    pub typ: String,
    /// Must equal the user's current `session_version`.
    #[serde(default)]
    pub session_version: Option<String>,
    /// Expiry (unix seconds).
    pub exp: i64,
    /// Issued at (unix seconds).
    #[serde(default)]
    pub iat: i64,
    /// Refresh token id (rotated on every refresh).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    /// Refresh session id (stable across rotations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
}

/// Sign a token.
pub fn issue(key: &[u8], typ: TokenType, sub: &str, session_version: &str, ttl_secs: i64, jti: Option<&str>, sid: Option<&str>) -> String {
    let now = chrono::Utc::now().timestamp();
    let claims = Claims {
        sub: sub.to_owned(),
        typ: typ.as_str().to_owned(),
        session_version: Some(session_version.to_owned()),
        exp: now + ttl_secs.max(1),
        iat: now,
        jti: jti.map(str::to_owned),
        sid: sid.map(str::to_owned),
    };
    // HS256 signing of a serialisable struct with a byte key cannot fail
    encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(key)).unwrap_or_default()
}

/// Verify signature, expiry (no leeway) and the `type` claim.
pub fn verify(key: &[u8], token: &str, expected: TokenType) -> Option<Claims> {
    let mut v = Validation::new(Algorithm::HS256);
    v.leeway = 0;
    v.set_required_spec_claims(&["exp", "sub"]);
    let data = decode::<Claims>(token, &DecodingKey::from_secret(key), &v).ok()?;
    (data.claims.typ == expected.as_str()).then_some(data.claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip_and_types_do_not_mix() {
        let k = [7u8; 32];
        let a = issue(&k, TokenType::Access, "u", "v1", 60, None, None);
        let c = verify(&k, &a, TokenType::Access).unwrap();
        assert_eq!((c.sub.as_str(), c.session_version.as_deref(), c.typ.as_str()), ("u", Some("v1"), "access"));
        assert!(verify(&k, &a, TokenType::Refresh).is_none());
        let r = issue(&k, TokenType::Refresh, "u", "v1", 60, Some("j"), Some("s"));
        let rc = verify(&k, &r, TokenType::Refresh).unwrap();
        assert_eq!((rc.jti.as_deref(), rc.sid.as_deref()), (Some("j"), Some("s")));
        assert!(verify(&k, &r, TokenType::Access).is_none());
        assert!(verify(&[8u8; 32], &a, TokenType::Access).is_none(), "wrong key");
        assert!(verify(&k, "garbage", TokenType::Access).is_none());
    }

    #[test]
    fn expired_and_unsigned_tokens_are_rejected() {
        let k = [1u8; 32];
        let claims = Claims { sub: "u".into(), typ: "access".into(), session_version: None, exp: chrono::Utc::now().timestamp() - 5, iat: 0, jti: None, sid: None };
        let old = encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(&k)).unwrap();
        assert!(verify(&k, &old, TokenType::Access).is_none());
        // alg=none token (header {"alg":"none"}) must not verify
        let none = format!("{}.{}.", "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0", old.split('.').nth(1).unwrap());
        assert!(verify(&k, &none, TokenType::Access).is_none());
    }
}

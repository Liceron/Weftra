//! Password hashing compatible with Langflow: bcrypt, secret truncated to 72 bytes, NUL bytes rejected.
//! A Langflow `$2b$12$...` hash verifies here unchanged. Hashing runs on the blocking pool.

use crate::error::ApiError;

/// bcrypt only reads the first 72 bytes of the secret.
const BCRYPT_MAX_BYTES: usize = 72;

/// Validate a new password: not empty, no NUL byte (bcrypt would silently stop at it).
pub fn validate(password: &str) -> Result<(), ApiError> {
    if password.is_empty() {
        return Err(ApiError::bad_request("Password must not be empty"));
    }
    if password.as_bytes().contains(&0) {
        return Err(ApiError::bad_request("Password must not contain NUL bytes"));
    }
    Ok(())
}

fn truncated(password: &str) -> Vec<u8> {
    password.as_bytes().iter().copied().take(BCRYPT_MAX_BYTES).collect()
}

/// bcrypt hash (`$2b$<cost>$...`) of a validated password.
pub async fn hash(password: &str, cost: u32) -> Result<String, ApiError> {
    validate(password)?;
    let secret = truncated(password);
    tokio::task::spawn_blocking(move || bcrypt::hash(secret, cost))
        .await
        .map_err(|_| ApiError::internal("password hashing failed"))?
        .map_err(|_| ApiError::internal("password hashing failed"))
}

/// Constant-time bcrypt verification; malformed hashes and NUL-containing secrets never verify.
pub async fn verify(password: &str, hash: &str) -> bool {
    if password.as_bytes().contains(&0) {
        return false;
    }
    let secret = truncated(password);
    let hash = hash.to_owned();
    tokio::task::spawn_blocking(move || bcrypt::verify(secret, &hash).unwrap_or(false)).await.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hashes_verify_and_long_secrets_truncate_like_langflow() {
        let h = hash("correct horse", 4).await.unwrap();
        assert!(h.starts_with("$2b$04$"));
        assert!(verify("correct horse", &h).await);
        assert!(!verify("wrong", &h).await);
        assert!(!verify("correct horse", "not-a-hash").await);
        let long = "x".repeat(100);
        let h = hash(&long, 4).await.unwrap();
        assert!(verify(&"x".repeat(72), &h).await, "only the first 72 bytes count");
        assert!(hash("", 4).await.is_err());
        assert!(hash("a\0b", 4).await.is_err());
        assert!(!verify("a\0b", &h).await);
    }

    #[tokio::test]
    async fn a_cost_12_bcrypt_hash_as_written_by_python_bcrypt_verifies() {
        // `$2b$` hash of "hunter2" with an all-zero salt (the bcrypt crate's own reference vector).
        let h = "$2b$12$......................21jzCB1r6pN6rp5O2Ev0ejjTAboskKm";
        assert!(verify("hunter2", h).await);
        assert!(!verify("hunter3", h).await);
    }
}

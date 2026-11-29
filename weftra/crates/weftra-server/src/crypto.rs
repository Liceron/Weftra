//! AES-256-GCM encryption of stored secrets (variable values).
//!
//! Ciphertext format: `base64(nonce[12] || ciphertext+tag)`. The key never appears in logs or errors.

use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::config::SecretKeySource;

/// Encryption failure (never contains key material or plaintext).
#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    /// The stored value is not valid ciphertext for this key.
    #[error("cannot decrypt stored value (wrong key or corrupted data)")]
    Decrypt,
    /// Encryption failed.
    #[error("encryption failed")]
    Encrypt,
    /// The key file could not be read or written.
    #[error("secret key file error: {0}")]
    KeyFile(String),
}

/// Symmetric cipher for secrets at rest, plus the JWT signing key derived from the same secret.
#[derive(Clone)]
pub struct Crypto {
    cipher: Aes256Gcm,
    jwt_key: [u8; 32],
}

impl std::fmt::Debug for Crypto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Crypto(..)")
    }
}

/// Domain-separation label of the JWT signing subkey.
const JWT_KEY_LABEL: &[u8] = b"weftra/jwt-hs256/v1";

impl Crypto {
    /// From a raw 32-byte key. The JWT key is `HMAC-SHA256(key, label)`, so a token signature never
    /// reveals anything about the encryption key.
    pub fn from_key(key: [u8; 32]) -> Self {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&key).expect("HMAC accepts any key length");
        mac.update(JWT_KEY_LABEL);
        let jwt_key: [u8; 32] = mac.finalize().into_bytes().into();
        Self { cipher: Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key)), jwt_key }
    }
    /// The HS256 signing key for session tokens.
    pub fn jwt_key(&self) -> &[u8; 32] {
        &self.jwt_key
    }
    /// From a passphrase (SHA-256 of its bytes).
    pub fn from_passphrase(p: &str) -> Self {
        Self::from_key(Sha256::digest(p.as_bytes()).into())
    }
    /// A random key (process lifetime only).
    pub fn random() -> Self {
        let mut k = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut k);
        Self::from_key(k)
    }
    /// Read the 64-hex-char key file, creating it with a random key when it does not exist.
    pub fn load_or_create(path: &Path) -> Result<Self, CryptoError> {
        match std::fs::read_to_string(path) {
            Ok(s) => {
                let bytes = hex::decode(s.trim()).map_err(|_| CryptoError::KeyFile("key file must contain 64 hex characters".into()))?;
                let key: [u8; 32] = bytes.try_into().map_err(|_| CryptoError::KeyFile("key file must contain 64 hex characters".into()))?;
                Ok(Self::from_key(key))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut key = [0u8; 32];
                rand::rngs::OsRng.fill_bytes(&mut key);
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| CryptoError::KeyFile(e.to_string()))?;
                }
                write_private(path, hex::encode(key).as_bytes()).map_err(|e| CryptoError::KeyFile(e.to_string()))?;
                Ok(Self::from_key(key))
            }
            Err(e) => Err(CryptoError::KeyFile(e.to_string())),
        }
    }
    /// Build from a configured source.
    pub fn from_source(src: &SecretKeySource) -> Result<Self, CryptoError> {
        match src {
            SecretKeySource::Bytes(b) => Ok(Self::from_key(*b)),
            SecretKeySource::Passphrase(p) => Ok(Self::from_passphrase(p)),
            SecretKeySource::File(p) => Self::load_or_create(p),
            SecretKeySource::Ephemeral => Ok(Self::random()),
        }
    }
    /// Encrypt `plaintext` with a fresh random nonce.
    pub fn encrypt(&self, plaintext: &str) -> Result<String, CryptoError> {
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let ct = self.cipher.encrypt(Nonce::from_slice(&nonce), plaintext.as_bytes()).map_err(|_| CryptoError::Encrypt)?;
        let mut out = nonce.to_vec();
        out.extend(ct);
        Ok(STANDARD.encode(out))
    }
    /// Decrypt a value produced by [`Crypto::encrypt`].
    pub fn decrypt(&self, token: &str) -> Result<String, CryptoError> {
        let raw = STANDARD.decode(token).map_err(|_| CryptoError::Decrypt)?;
        if raw.len() < 12 + 16 {
            return Err(CryptoError::Decrypt);
        }
        let (nonce, ct) = raw.split_at(12);
        let pt = self.cipher.decrypt(Nonce::from_slice(nonce), ct).map_err(|_| CryptoError::Decrypt)?;
        String::from_utf8(pt).map_err(|_| CryptoError::Decrypt)
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_nonce_uniqueness() {
        let c = Crypto::from_passphrase("k");
        let a = c.encrypt("sk-secret").unwrap();
        let b = c.encrypt("sk-secret").unwrap();
        assert_ne!(a, b);
        assert!(!a.contains("sk-secret"));
        assert_eq!(c.decrypt(&a).unwrap(), "sk-secret");
        assert_eq!(c.decrypt(&c.encrypt("").unwrap()).unwrap(), "");
    }

    #[test]
    fn wrong_key_and_tampering_fail() {
        let c = Crypto::from_passphrase("k");
        let t = c.encrypt("v").unwrap();
        assert!(Crypto::from_passphrase("other").decrypt(&t).is_err());
        let mut raw = STANDARD.decode(&t).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 1;
        assert!(c.decrypt(&STANDARD.encode(raw)).is_err());
        assert!(c.decrypt("not base64!!").is_err());
        assert!(c.decrypt("AAAA").is_err());
    }

    #[test]
    fn key_file_is_created_once_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/secret.key");
        let c1 = Crypto::load_or_create(&p).unwrap();
        let t = c1.encrypt("x").unwrap();
        let c2 = Crypto::load_or_create(&p).unwrap();
        assert_eq!(c2.decrypt(&t).unwrap(), "x");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::write(&p, "zz").unwrap();
        assert!(Crypto::load_or_create(&p).is_err());
    }
}

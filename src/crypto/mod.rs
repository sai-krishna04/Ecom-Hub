//! Encryption of marketplace credentials (the `_enc` columns).
//!
//! AES-256-GCM with the key from `CREDENTIAL_KEY`. Every value gets a fresh
//! random 12-byte nonce, stored in front of the ciphertext:
//!
//! ```text
//! | nonce (12 bytes) | ciphertext + authentication tag |
//! ```
//!
//! The key never enters the database, so a database dump alone reveals nothing.

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};

use crate::error::ApiError;

const NONCE_LEN: usize = 12;

pub fn encrypt(key: &[u8; 32], plaintext: &str) -> Result<Vec<u8>, ApiError> {
    let cipher = Aes256Gcm::new(&(*key).into());

    let mut nonce = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|err| failed("random nonce", err))?;

    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce), plaintext.as_bytes())
        .map_err(|err| failed("encrypt", err))?;

    let mut stored = nonce.to_vec();
    stored.extend(ciphertext);
    Ok(stored)
}

/// Fails if the value was changed, or was encrypted with another key.
pub fn decrypt(key: &[u8; 32], stored: &[u8]) -> Result<String, ApiError> {
    if stored.len() < NONCE_LEN {
        return Err(failed("decrypt", "stored value is too short"));
    }
    let (nonce, ciphertext) = stored.split_at(NONCE_LEN);
    let nonce: [u8; NONCE_LEN] = nonce.try_into().expect("split at NONCE_LEN");

    let cipher = Aes256Gcm::new(&(*key).into());
    let plaintext = cipher
        .decrypt(&Nonce::from(nonce), ciphertext)
        .map_err(|_| failed("decrypt", "wrong CREDENTIAL_KEY or damaged value"))?;

    String::from_utf8(plaintext).map_err(|err| failed("decrypt", err))
}

fn failed(step: &str, reason: impl std::fmt::Display) -> ApiError {
    tracing::error!("credential encryption: {step} failed: {reason}");
    ApiError::Internal
}

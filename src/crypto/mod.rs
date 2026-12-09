//! Encryption of marketplace credentials (the `_enc` columns).
//!
//! AES-256-GCM. Every value gets a fresh random 12-byte nonce and is stored as
//!
//! ```text
//! | version (1) | key ID (1) | nonce (12) | ciphertext + authentication tag |
//! ```
//!
//! - **Bound to its place.** The associated data is
//!   `v1|{org_id}|{table}|{row_id}|{column}`. A value copied to another row,
//!   column or organization does not decrypt: one organization's token
//!   cannot be planted on another's account.
//! - **Key rotation.** The key ID names the key that sealed the value (the
//!   first byte of the key's SHA-256). Put the new key in CREDENTIAL_KEY and
//!   the old one in CREDENTIAL_KEYS_PREVIOUS, run `migrate`, which reseals
//!   every value with the new key, then drop the old one.
//! - Values written before this format (nonce + ciphertext, no associated
//!   data) are read only by `migrate`, which reseals them; the server itself
//!   refuses them.
//!
//! The keys never enter the database, so a database dump alone reveals nothing.

use std::fmt;

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use sha2::{Digest, Sha256};

use crate::error::ApiError;

const VERSION: u8 = 1;
const HEADER_LEN: usize = 2;
const NONCE_LEN: usize = 12;

/// Where a value lives. Sealing and opening must name the same place.
#[derive(Clone, Copy)]
pub struct Aad<'a> {
    pub org_id: &'a str,
    pub table: &'a str,
    pub row_id: &'a str,
    pub column: &'a str,
}

impl<'a> Aad<'a> {
    pub fn new(org_id: &'a str, table: &'a str, row_id: &'a str, column: &'a str) -> Self {
        Self {
            org_id,
            table,
            row_id,
            column,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        format!(
            "v{VERSION}|{}|{}|{}|{}",
            self.org_id, self.table, self.row_id, self.column
        )
        .into_bytes()
    }
}

struct Key {
    id: u8,
    cipher: Aes256Gcm,
}

impl Key {
    fn new(bytes: [u8; 32]) -> Self {
        Self {
            id: Sha256::digest(bytes)[0],
            cipher: Aes256Gcm::new(&bytes.into()),
        }
    }
}

/// The current key, which seals, and earlier keys, which only open.
pub struct Keyring {
    current: Key,
    previous: Vec<Key>,
    placeholder: bool,
}

// Never prints a key, only key IDs.
impl fmt::Debug for Keyring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let previous: Vec<u8> = self.previous.iter().map(|key| key.id).collect();
        f.debug_struct("Keyring")
            .field("current_id", &self.current.id)
            .field("previous_ids", &previous)
            .finish()
    }
}

/// Whether a stored value is up to date or must be resealed by `migrate`.
#[derive(Debug, PartialEq)]
pub enum Freshness {
    /// Current format, current key.
    Current,
    /// Current format, an earlier key.
    OldKey,
    /// The format from before versioning.
    Legacy,
}

impl Keyring {
    pub fn new(current: [u8; 32], previous: Vec<[u8; 32]>) -> Self {
        Self {
            placeholder: current == [0; 32],
            current: Key::new(current),
            previous: previous.into_iter().map(Key::new).collect(),
        }
    }

    /// Whether the current key is all zeros (a placeholder, never a real key).
    pub fn is_placeholder(&self) -> bool {
        self.placeholder
    }

    pub fn seal(&self, plaintext: &str, aad: Aad<'_>) -> Result<Vec<u8>, ApiError> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|err| failed("random nonce", err))?;
        let ciphertext = self
            .current
            .cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: &aad.bytes(),
                },
            )
            .map_err(|err| failed("encrypt", err))?;

        let mut stored = Vec::with_capacity(HEADER_LEN + NONCE_LEN + ciphertext.len());
        stored.push(VERSION);
        stored.push(self.current.id);
        stored.extend_from_slice(&nonce);
        stored.extend(ciphertext);
        Ok(stored)
    }

    /// Fails if the value was changed, moved from elsewhere, sealed with an
    /// unknown key, or is in the old format.
    pub fn open(&self, stored: &[u8], aad: Aad<'_>) -> Result<String, ApiError> {
        self.try_open(stored, aad)
            .map_err(|reason| failed("decrypt", reason))
    }

    /// Whether this value opens, in the current format, for this row. Logs
    /// nothing (for `migrate`, which then reseals what does not).
    pub fn opens(&self, stored: &[u8], aad: Aad<'_>) -> bool {
        self.try_open(stored, aad).is_ok()
    }

    fn try_open(&self, stored: &[u8], aad: Aad<'_>) -> Result<String, String> {
        if stored.len() < HEADER_LEN + NONCE_LEN || stored[0] != VERSION {
            return Err(format!(
                "{}.{} of {} is not in the current format; run: marketplace-middleware migrate",
                aad.table, aad.column, aad.row_id
            ));
        }
        let key_id = stored[1];
        let (nonce, ciphertext) = stored[HEADER_LEN..].split_at(NONCE_LEN);
        let nonce = Nonce::from(<[u8; NONCE_LEN]>::try_from(nonce).expect("split at NONCE_LEN"));
        let aad_bytes = aad.bytes();
        // Usually one candidate; two keys can share a one-byte ID.
        let plaintext = std::iter::once(&self.current)
            .chain(&self.previous)
            .filter(|key| key.id == key_id)
            .find_map(|key| {
                key.cipher
                    .decrypt(
                        &nonce,
                        Payload {
                            msg: ciphertext,
                            aad: &aad_bytes,
                        },
                    )
                    .ok()
            })
            .ok_or_else(|| {
                format!(
                    "{}.{} of {}: wrong key, damaged, or copied from another row",
                    aad.table, aad.column, aad.row_id
                )
            })?;
        String::from_utf8(plaintext).map_err(|err| err.to_string())
    }

    /// How a stored value stands; used by `migrate` to find what to reseal.
    pub fn freshness(&self, stored: &[u8]) -> Freshness {
        match stored {
            [VERSION, id, ..]
                if stored.len() >= HEADER_LEN + NONCE_LEN && *id == self.current.id =>
            {
                Freshness::Current
            }
            [VERSION, id, ..]
                if stored.len() >= HEADER_LEN + NONCE_LEN
                    && self.previous.iter().any(|key| key.id == *id) =>
            {
                Freshness::OldKey
            }
            _ => Freshness::Legacy,
        }
    }

    /// Open a value in any format this keyring can read: the current one
    /// (with any key) or the old one. For `migrate` only.
    pub fn open_any(&self, stored: &[u8], aad: Aad<'_>) -> Result<String, ApiError> {
        if let Ok(text) = self.try_open(stored, aad) {
            return Ok(text);
        }
        if stored.len() < NONCE_LEN {
            return Err(failed("decrypt", "stored value is too short"));
        }
        let (nonce, ciphertext) = stored.split_at(NONCE_LEN);
        let nonce = Nonce::from(<[u8; NONCE_LEN]>::try_from(nonce).expect("split at NONCE_LEN"));
        std::iter::once(&self.current)
            .chain(&self.previous)
            .find_map(|key| key.cipher.decrypt(&nonce, ciphertext).ok())
            .ok_or_else(|| {
                failed(
                    "decrypt",
                    format!(
                        "{}.{} of {}: no configured key opens it",
                        aad.table, aad.column, aad.row_id
                    ),
                )
            })
            .and_then(|plaintext| {
                String::from_utf8(plaintext).map_err(|err| failed("decrypt", err))
            })
    }
}

fn failed(step: &str, reason: impl fmt::Display) -> ApiError {
    tracing::error!("credential encryption: {step} failed: {reason}");
    ApiError::Internal
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyring() -> Keyring {
        Keyring::new([7; 32], vec![])
    }
    const HERE: Aad<'static> = Aad {
        org_id: "o-01",
        table: "amazon_cred",
        row_id: "a-01",
        column: "refresh_token_enc",
    };

    #[test]
    fn a_value_opens_where_it_was_sealed() {
        let keys = keyring();
        let stored = keys.seal("Atzr|secret", HERE).unwrap();
        assert_eq!(stored[0], VERSION);
        assert_eq!(keys.open(&stored, HERE).unwrap(), "Atzr|secret");
        // A fresh nonce each time.
        assert_ne!(stored, keys.seal("Atzr|secret", HERE).unwrap());
        assert_eq!(keys.freshness(&stored), Freshness::Current);
    }

    #[test]
    fn a_value_moved_anywhere_else_does_not_open() {
        let keys = keyring();
        let stored = keys.seal("token", HERE).unwrap();
        for moved in [
            Aad {
                org_id: "o-02",
                ..HERE
            },
            Aad {
                row_id: "a-02",
                ..HERE
            },
            Aad {
                column: "client_secret_enc",
                ..HERE
            },
            Aad {
                table: "flipkart_cred",
                ..HERE
            },
        ] {
            assert!(keys.open(&stored, moved).is_err());
        }
    }

    #[test]
    fn tampering_and_a_wrong_key_are_refused() {
        let keys = keyring();
        let mut stored = keys.seal("token", HERE).unwrap();
        let last = stored.len() - 1;
        stored[last] ^= 1;
        assert!(keys.open(&stored, HERE).is_err());
        let stored = keys.seal("token", HERE).unwrap();
        assert!(Keyring::new([8; 32], vec![]).open(&stored, HERE).is_err());
        assert!(keys.open(&[1, 2, 3], HERE).is_err());
    }

    #[test]
    fn an_old_key_still_opens_and_is_reported_for_resealing() {
        let old = keyring();
        let stored = old.seal("token", HERE).unwrap();
        let rotated = Keyring::new([9; 32], vec![[7; 32]]);
        assert_eq!(rotated.open(&stored, HERE).unwrap(), "token");
        assert_eq!(rotated.freshness(&stored), Freshness::OldKey);
    }

    #[test]
    fn the_old_format_is_read_only_by_migrate() {
        // nonce + ciphertext without associated data: how values were stored before.
        let cipher = Aes256Gcm::new(&[7u8; 32].into());
        let nonce = [3u8; NONCE_LEN];
        let mut legacy = nonce.to_vec();
        legacy.extend(cipher.encrypt(&Nonce::from(nonce), &b"token"[..]).unwrap());

        let keys = keyring();
        assert_eq!(keys.freshness(&legacy), Freshness::Legacy);
        assert!(keys.open(&legacy, HERE).is_err());
        assert_eq!(keys.open_any(&legacy, HERE).unwrap(), "token");
    }

    #[test]
    fn debug_never_shows_a_key() {
        let shown = format!("{:?}", keyring());
        assert!(shown.contains("current_id"));
        assert!(!shown.contains("7, 7"));
        assert!(Keyring::new([0; 32], vec![]).is_placeholder());
        assert!(!keyring().is_placeholder());
    }
}

//! Optional encryption of row messages on Discord.
//!
//! With `[encryption] enabled = true`, every row is written as
//! `🔒 enc1:<key id>:<base64 of nonce + ciphertext>`, using XChaCha20-Poly1305 with a random
//! nonce per message. The key id (the start of the key's SHA-256) says which key was used, so old
//! keys can still be read after `disql rekey`. Tampered or wrongly-keyed messages fail to open
//! instead of being misread.
//!
//! Reading works whatever the setting: plain rows are read as they are, encrypted rows with any
//! known key. Rows whose format doesn't match the setting are rewritten (see [`Opened::rewrite`]).

use crate::error::{DisqlError, Result};
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, Generate, Key, KeyInit},
};
use sha2::{Digest, Sha256};

const PREFIX: &str = "🔒 enc1:";
const NONCE_LEN: usize = 24;

fn err(e: impl std::fmt::Display) -> DisqlError {
    DisqlError::Row(format!("encryption: {e}"))
}

struct Key32 {
    id: String,
    cipher: XChaCha20Poly1305,
}

impl Key32 {
    fn from_base64(text: &str) -> Result<Self> {
        let bytes = B64
            .decode(text.trim())
            .map_err(|_| DisqlError::Config("encryption key isn't valid base64".into()))?;
        if bytes.len() != 32 {
            return Err(DisqlError::Config(format!(
                "encryption key must be 32 bytes, this one is {}",
                bytes.len()
            )));
        }
        let id: String = Sha256::digest(&bytes)[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let cipher = XChaCha20Poly1305::new_from_slice(&bytes).map_err(err)?;
        Ok(Self { id, cipher })
    }
}

/// The keys DisQL knows, and whether new rows should be encrypted.
pub struct Cipher {
    /// Used to encrypt (when `encrypt` is on) and to read.
    current: Option<Key32>,
    /// Older keys, only for reading (after `disql rekey`).
    old: Vec<Key32>,
    encrypt: bool,
}

impl std::fmt::Debug for Cipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print keys.
        f.debug_struct("Cipher")
            .field("encrypt", &self.encrypt)
            .field("key_id", &self.current.as_ref().map(|k| &k.id))
            .field("old_keys", &self.old.len())
            .finish()
    }
}

/// A message's text after [`Cipher::open`].
#[derive(Debug)]
pub struct Opened {
    pub text: String,
    /// The message isn't in the format the settings ask for (plain while encryption is on,
    /// encrypted while it's off, or encrypted with an old key), so it should be written again.
    pub rewrite: bool,
}

impl Default for Cipher {
    fn default() -> Self {
        Self::plain()
    }
}

/// A new random key, as base64 (what goes in `disql.toml`).
pub fn new_key() -> String {
    B64.encode(Key::<XChaCha20Poly1305>::generate())
}

/// Whether a message body is an encrypted row.
pub fn is_encrypted(body: &str) -> bool {
    body.trim_start().starts_with(PREFIX)
}

impl Cipher {
    /// `key` and `old_keys` are base64. `encrypt` needs a key.
    pub fn new(encrypt: bool, key: Option<&str>, old_keys: &[String]) -> Result<Self> {
        let current = key
            .filter(|k| !k.trim().is_empty())
            .map(Key32::from_base64)
            .transpose()?;
        if encrypt && current.is_none() {
            return Err(DisqlError::Config(
                "encryption is on but there's no key: run `disql encrypt`, or set `key` under [encryption] or DISQL_KEY"
                    .into(),
            ));
        }
        let old = old_keys
            .iter()
            .map(|k| Key32::from_base64(k))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            current,
            old,
            encrypt,
        })
    }

    /// A cipher that never encrypts and knows no keys (plain rows only).
    pub fn plain() -> Self {
        Self {
            current: None,
            old: Vec::new(),
            encrypt: false,
        }
    }

    pub fn encrypting(&self) -> bool {
        self.encrypt
    }

    /// Text for a row message: encrypted if encryption is on, otherwise unchanged.
    pub fn seal(&self, text: &str) -> String {
        match (&self.current, self.encrypt) {
            (Some(key), true) => format!(
                "{PREFIX}{}:{}",
                key.id,
                B64.encode(self.seal_bytes_with(key, text.as_bytes()))
            ),
            _ => text.to_owned(),
        }
    }

    fn seal_bytes_with(&self, key: &Key32, data: &[u8]) -> Vec<u8> {
        let nonce = XNonce::generate();
        let mut out = nonce.to_vec();
        out.extend(
            key.cipher
                .encrypt(&nonce, data)
                .expect("encryption can't fail"),
        );
        out
    }

    /// Encrypts a file (for backups posted on Discord). `None` if encryption is off.
    pub fn seal_bytes(&self, data: &[u8]) -> Option<Vec<u8>> {
        let key = self.current.as_ref().filter(|_| self.encrypt)?;
        let mut out = format!("DISQLENC1:{}:", key.id).into_bytes();
        out.extend(self.seal_bytes_with(key, data));
        Some(out)
    }

    /// Decrypts a file made by [`Cipher::seal_bytes`].
    pub fn open_bytes(&self, data: &[u8]) -> Result<Vec<u8>> {
        let rest = data
            .strip_prefix(b"DISQLENC1:")
            .ok_or_else(|| err("not a DisQL encrypted file"))?;
        let colon = rest
            .iter()
            .position(|b| *b == b':')
            .ok_or_else(|| err("damaged file"))?;
        let id = std::str::from_utf8(&rest[..colon]).map_err(err)?;
        self.decrypt(id, &rest[colon + 1..])
    }

    fn key(&self, id: &str) -> Option<&Key32> {
        self.current.iter().chain(&self.old).find(|k| k.id == id)
    }

    fn decrypt(&self, id: &str, data: &[u8]) -> Result<Vec<u8>> {
        let key = self.key(id).ok_or_else(|| {
            err(format!(
                "this was encrypted with key {id}, which isn't in disql.toml (set it as `key` or in `old_keys` under [encryption])"
            ))
        })?;
        if data.len() < NONCE_LEN {
            return Err(err("damaged message"));
        }
        let nonce = XNonce::try_from(&data[..NONCE_LEN]).map_err(|_| err("damaged message"))?;
        key.cipher
            .decrypt(&nonce, &data[NONCE_LEN..])
            .map_err(|_| err("the message was changed or the key is wrong"))
    }

    /// Reads a row message: decrypts it if it's encrypted, and says whether it should be rewritten.
    pub fn open(&self, body: &str) -> Result<Opened> {
        let trimmed = body.trim_start();
        let Some(rest) = trimmed.strip_prefix(PREFIX) else {
            return Ok(Opened {
                text: body.to_owned(),
                rewrite: self.encrypt,
            });
        };
        let (id, data) = rest
            .trim_end()
            .split_once(':')
            .ok_or_else(|| err("damaged message"))?;
        let bytes = B64.decode(data).map_err(|_| err("damaged message"))?;
        let plain = self.decrypt(id, &bytes)?;
        let text = String::from_utf8(plain).map_err(|_| err("damaged message"))?;
        let current = self.current.as_ref().is_some_and(|k| k.id == id);
        Ok(Opened {
            text,
            rewrite: !self.encrypt || !current,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_rewrite_flags() {
        let k1 = new_key();
        let k2 = new_key();
        let on = Cipher::new(true, Some(&k1), &[]).unwrap();
        let row = r#"{"id":1,"name":"bob 🔑"}"#;
        let sealed = on.seal(row);
        assert!(is_encrypted(&sealed) && !sealed.contains("bob"));
        assert_ne!(on.seal(row), sealed, "a fresh nonce every time");
        let o = on.open(&sealed).unwrap();
        assert_eq!((o.text.as_str(), o.rewrite), (row, false));
        // Plain rows are read, but should be rewritten encrypted.
        assert!(on.open(row).unwrap().rewrite);

        // After a rekey the old key still reads, and the row should be rewritten with the new key.
        let rekeyed = Cipher::new(true, Some(&k2), std::slice::from_ref(&k1)).unwrap();
        let o = rekeyed.open(&sealed).unwrap();
        assert_eq!((o.text.as_str(), o.rewrite), (row, true));

        // Turned off: encrypted rows are read and should be rewritten plain; plain rows are fine.
        let off = Cipher::new(false, Some(&k1), &[]).unwrap();
        assert!(off.open(&sealed).unwrap().rewrite);
        assert!(!off.open(row).unwrap().rewrite);
        assert_eq!(off.seal(row), row);

        // Wrong key, or a changed message, fails instead of giving garbage.
        let other = Cipher::new(true, Some(&k2), &[]).unwrap();
        assert!(other.open(&sealed).is_err());
        let mut tampered = sealed.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert!(on.open(&tampered).is_err());

        // Files.
        let file = on.seal_bytes(b"backup data").unwrap();
        assert_eq!(on.open_bytes(&file).unwrap(), b"backup data");
        assert!(off.seal_bytes(b"x").is_none());

        // Bad settings.
        assert!(Cipher::new(true, None, &[]).is_err());
        assert!(Cipher::new(false, Some("not base64!"), &[]).is_err());
        assert!(Cipher::new(false, Some(&B64.encode([1u8; 16])), &[]).is_err());
    }
}

//! Encrypting Tumblr tokens before they go into the database.

use aes_gcm::aead::{Aead, Generate};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use secrecy::SecretString;

const NONCE_LEN: usize = 12;

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("encrypted value is too short to be valid")]
    TooShort,
    #[error("could not decrypt: wrong key or tampered data")]
    Decrypt,
}

/// Encrypt `plaintext` with AES-256-GCM. The output is a fresh random 12-byte nonce followed
/// by the ciphertext (which includes GCM's authentication tag).
pub fn encrypt(key: &[u8; 32], plaintext: &str) -> Vec<u8> {
    let cipher = Aes256Gcm::new(key.into());
    // A nonce must never be reused with the same key, so we draw a new random one every time
    // and store it next to the ciphertext.
    let nonce = Nonce::generate();
    let ciphertext = cipher
        .encrypt(&nonce, plaintext.as_bytes())
        .expect("AES-GCM encryption of an in-memory string cannot fail");
    let mut blob = nonce.to_vec();
    blob.extend_from_slice(&ciphertext);
    blob
}

/// Reverse of [`encrypt`]. Fails if the key is wrong or the bytes were changed.
pub fn decrypt(key: &[u8; 32], blob: &[u8]) -> Result<SecretString, CryptoError> {
    if blob.len() < NONCE_LEN {
        return Err(CryptoError::TooShort);
    }
    // `split_at` cuts the slice in two: the nonce first, then the ciphertext.
    let (nonce, ciphertext) = blob.split_at(NONCE_LEN);
    let nonce = Nonce::try_from(nonce).map_err(|_| CryptoError::TooShort)?;
    let cipher = Aes256Gcm::new(key.into());
    let plaintext = cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|_| CryptoError::Decrypt)?;
    let text = String::from_utf8(plaintext).map_err(|_| CryptoError::Decrypt)?;
    Ok(SecretString::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::ExposeSecret;

    const KEY: [u8; 32] = [7; 32];

    #[test]
    fn encrypt_then_decrypt_roundtrips() {
        let blob = encrypt(&KEY, "my-access-token");
        assert_eq!(
            decrypt(&KEY, &blob).unwrap().expose_secret(),
            "my-access-token"
        );
    }

    #[test]
    fn decrypt_with_wrong_key_fails() {
        let blob = encrypt(&KEY, "my-access-token");
        assert!(matches!(
            decrypt(&[8; 32], &blob),
            Err(CryptoError::Decrypt)
        ));
    }

    #[test]
    fn encrypting_twice_gives_different_blobs() {
        // A fresh nonce each time means equal inputs don't produce equal outputs.
        assert_ne!(encrypt(&KEY, "same"), encrypt(&KEY, "same"));
    }

    #[test]
    fn tampered_blob_fails_to_decrypt() {
        let mut blob = encrypt(&KEY, "my-access-token");
        let last = blob.len() - 1;
        blob[last] ^= 1;
        assert!(matches!(decrypt(&KEY, &blob), Err(CryptoError::Decrypt)));
    }

    #[test]
    fn too_short_blob_is_rejected() {
        assert!(matches!(
            decrypt(&KEY, &[1, 2, 3]),
            Err(CryptoError::TooShort)
        ));
    }
}

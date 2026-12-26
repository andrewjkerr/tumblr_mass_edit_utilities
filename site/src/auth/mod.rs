pub mod allowlist;
pub mod csrf;
pub mod login;
pub mod session;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;

/// 32 random bytes as URL-safe text (43 characters). Used for CSRF tokens, the OAuth `state`
/// and the PKCE verifier.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

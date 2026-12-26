//! CSRF protection. Every logged-in page that has a POST form includes a secret token in a
//! hidden field; the server only accepts the POST if the token matches the one stored in
//! the user's session. A malicious site can make your browser send a POST, but it cannot
//! read the token, so it cannot forge a valid one.

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use subtle::ConstantTimeEq;
use tower_sessions::Session;

const CSRF_KEY: &str = "csrf";

/// The session's CSRF token, created on first use.
pub async fn token(session: &Session) -> Result<String, tower_sessions::session::Error> {
    if let Some(existing) = session.get::<String>(CSRF_KEY).await? {
        return Ok(existing);
    }
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    session.insert(CSRF_KEY, &token).await?;
    Ok(token)
}

/// Check a token submitted in a form against the session's token. 403 if it doesn't match.
pub async fn verify(session: &Session, submitted: &str) -> Result<(), StatusCode> {
    let expected = session
        .get::<String>(CSRF_KEY)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::FORBIDDEN)?;
    // Compare in constant time so response timing can't leak how much of a guess was right.
    if expected.as_bytes().ct_eq(submitted.as_bytes()).into() {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

//! Everything that can go wrong when talking to Tumblr.

#[derive(Debug, thiserror::Error)]
pub enum TumblrError {
    /// HTTP 401: the token was rejected.
    #[error("Tumblr rejected our credentials (401)")]
    Unauthorized,
    /// HTTP 429: we have used up the app's rate limit.
    #[error("Tumblr rate limit reached (429)")]
    RateLimited,
    /// Any other non-success status. `message` is a short piece of the response body.
    #[error("Tumblr API error {status}: {message}")]
    Api { status: u16, message: String },
    /// We couldn't reach Tumblr at all.
    #[error("network error talking to Tumblr: {0}")]
    Network(#[from] reqwest::Error),
    /// We could not read or write the user's stored tokens (database or decryption problem).
    #[error("could not use stored Tumblr tokens: {0}")]
    Storage(String),
    /// Tumblr answered 2xx but the body wasn't what we expected.
    #[error("unexpected response from Tumblr: {0}")]
    Decode(String),
}

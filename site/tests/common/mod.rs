use std::collections::HashMap;
use std::sync::Arc;
use tumblr_site::config::Config;
use tumblr_site::web::AppState;

/// A Config with dummy values, built the same way production builds one.
pub fn test_config() -> Config {
    let env: HashMap<String, String> = [
        ("DATABASE_URL", "postgres://localhost/test"),
        ("BASE_URL", "https://example.ts.net"),
        ("BIND_ADDR", "127.0.0.1:3000"),
        ("TUMBLR_CLIENT_ID", "id"),
        ("TUMBLR_CLIENT_SECRET", "secret"),
        ("TOKEN_KEY", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
        ("SESSION_SECRET", "a-long-enough-session-secret"),
        ("ALLOWED_TUMBLR_NAMES", "alice"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    Config::from_map(&env).unwrap()
}

pub fn test_state() -> AppState {
    AppState {
        config: Arc::new(test_config()),
    }
}

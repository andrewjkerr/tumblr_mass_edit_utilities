//! Plain data types that mirror what Tumblr's API gives us.

/// One blog from Tumblr's `/user/info` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlogInfo {
    pub name: String,
    pub url: String,
    pub primary: bool,
}

/// What Tumblr's token endpoint gives back after a login or a refresh.
#[derive(Debug)]
pub struct TokenSet {
    pub access_token: secrecy::SecretString,
    /// Tumblr may or may not send a new refresh token; if it doesn't, we keep the old one.
    pub refresh_token: Option<secrecy::SecretString>,
    pub expires_in_secs: i64,
}

/// Who a token belongs to, from `/v2/user/info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserInfo {
    pub name: String,
    pub blogs: Vec<BlogInfo>,
}

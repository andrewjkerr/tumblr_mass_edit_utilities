//! Plain data types that mirror what Tumblr's API gives us.

/// One blog from Tumblr's `/user/info` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlogInfo {
    pub name: String,
    pub url: String,
    pub primary: bool,
}

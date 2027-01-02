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

/// A user's ID in our own database (not Tumblr's).
pub type UserId = uuid::Uuid;

/// What a post's `state` field says. Tumblr has more states than we care about (draft, queue,
/// ...); anything we don't recognise becomes `Other` so a surprise never breaks decoding, and
/// we never touch posts in a state we don't understand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PostState {
    Published,
    Private,
    #[serde(other)]
    Other,
}

/// The parts of a post we use.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct Post {
    #[serde(rename = "id_string")]
    pub id: String,
    pub post_url: String,
    pub reblog_key: String,
    pub state: PostState,
    #[serde(default)]
    pub is_pinned: bool,
    /// Tumblr's format: `"2020-01-01 12:00:00 GMT"`.
    pub date: String,
    /// A short piece of the post's text, for showing the post in a list.
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Which page of a blog's posts to fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostsQuery {
    /// Only posts before this Unix timestamp.
    pub before: Option<i64>,
    /// Tumblr's cursor for "the next page" (an opaque string).
    pub page_number: Option<String>,
    pub tag: Option<String>,
    pub limit: u32,
}

impl Default for PostsQuery {
    fn default() -> Self {
        PostsQuery {
            before: None,
            page_number: None,
            tag: None,
            limit: 50,
        }
    }
}

/// One page of posts, plus the cursor for the next page if there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostsPage {
    pub posts: Vec<Post>,
    pub next_page_number: Option<String>,
}

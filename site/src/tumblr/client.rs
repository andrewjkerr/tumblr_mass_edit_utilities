//! Talking to Tumblr's API.

use reqwest::Client;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::config::Config;
use crate::tumblr::error::TumblrError;
use std::future::Future;
use std::sync::Arc;

use sqlx::PgPool;
use url::Url;

use crate::db::connections::{self, StoredConnection};
use crate::jobs::limiter::{Budget, BudgetKeeper, BudgetWait, RecordOnlyBudget};
use crate::tumblr::oauth;
use crate::tumblr::types::{BlogInfo, Post, PostsPage, PostsQuery, UserId, UserInfo};

/// The HTTP client used for every call to Tumblr. Without time limits one stuck connection
/// would freeze the one worker (and every user's jobs) forever.
pub fn http_client(total_timeout: std::time::Duration) -> Client {
    Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(total_timeout)
        .build()
        .expect("the HTTP client settings are valid")
}

/// [`http_client`] with the timeout the app uses.
pub fn default_http_client() -> Client {
    http_client(std::time::Duration::from_secs(30))
}

/// Turn an HTTP response into either the JSON we expect or a [`TumblrError`]. Every call to
/// Tumblr goes through here, so odd answers (an HTML error page from a proxy, say) become an
/// error value instead of a panic.
pub(crate) async fn read_json<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, TumblrError> {
    let status = response.status();
    let body = response.text().await?;

    match status.as_u16() {
        401 => Err(TumblrError::Unauthorized),
        429 => Err(TumblrError::RateLimited),
        _ if !status.is_success() => Err(TumblrError::Api {
            status: status.as_u16(),
            message: body.chars().take(200).collect(),
        }),
        _ => serde_json::from_str(&body).map_err(|e| TumblrError::Decode(e.to_string())),
    }
}

// The shape of `/v2/user/info`. These structs only exist to match the JSON; we convert them
// into our own types straight away.
#[derive(Deserialize)]
struct Envelope<T> {
    response: T,
}

#[derive(Deserialize)]
struct UserInfoResponse {
    user: ApiUser,
}

#[derive(Deserialize)]
struct ApiUser {
    name: String,
    #[serde(default)]
    blogs: Vec<ApiBlog>,
}

#[derive(Deserialize)]
struct ApiBlog {
    name: String,
    url: String,
    #[serde(default)]
    primary: bool,
}

impl From<Envelope<UserInfoResponse>> for UserInfo {
    fn from(envelope: Envelope<UserInfoResponse>) -> UserInfo {
        let user = envelope.response.user;
        UserInfo {
            name: user.name,
            blogs: user
                .blogs
                .into_iter()
                .map(|b| BlogInfo {
                    name: b.name,
                    url: b.url,
                    primary: b.primary,
                })
                .collect(),
        }
    }
}

fn api_url(cfg: &Config, path: &str) -> Result<Url, TumblrError> {
    cfg.tumblr_api_base
        .join(path)
        .map_err(|e| TumblrError::Decode(e.to_string()))
}

/// `GET /v2/user/info`: who the token belongs to and which blogs they have. Used at login,
/// before the user has any stored tokens; everything after that goes through [`HttpTumblr`].
pub async fn fetch_user_info(
    http: &Client,
    cfg: &Config,
    access_token: &SecretString,
) -> Result<UserInfo, TumblrError> {
    let response = http
        .get(api_url(cfg, "v2/user/info")?)
        .bearer_auth(access_token.expose_secret())
        .send()
        .await?;
    let parsed: Envelope<UserInfoResponse> = read_json(response).await?;
    Ok(parsed.into())
}

// The shape of `/v2/blog/{blog}/posts`.
#[derive(Deserialize)]
struct PostsResponse {
    #[serde(default)]
    posts: Vec<Post>,
    #[serde(default, rename = "_links")]
    links: Option<Links>,
    total_posts: Option<i64>,
}

#[derive(Deserialize)]
struct Links {
    next: Option<NextLink>,
}

#[derive(Deserialize)]
struct NextLink {
    query_params: NextParams,
}

#[derive(Deserialize)]
struct NextParams {
    // Usually a string, but accept a number too rather than fail on it.
    page_number: Option<serde_json::Value>,
}

fn full_blog_name(blog: &str) -> String {
    if blog.contains('.') {
        blog.to_string()
    } else {
        format!("{blog}.tumblr.com")
    }
}

/// Refresh a little before the token actually expires.
const REFRESH_MARGIN: time::Duration = time::Duration::minutes(5);

/// What the rest of the app needs from Tumblr. Jobs are written against this trait so tests
/// can supply a fake. (The methods return `impl Future + Send` so the futures can be run on
/// tokio's multi-threaded runtime.)
pub trait TumblrApi: Send + Sync {
    fn user_info(&self, user: UserId)
    -> impl Future<Output = Result<UserInfo, TumblrError>> + Send;

    fn posts(
        &self,
        user: UserId,
        blog: &str,
        query: &PostsQuery,
    ) -> impl Future<Output = Result<PostsPage, TumblrError>> + Send;

    fn make_private(
        &self,
        user: UserId,
        blog: &str,
        post_id: &str,
    ) -> impl Future<Output = Result<(), TumblrError>> + Send;

    /// Publish a post again (the undo of `make_private`).
    fn make_published(
        &self,
        user: UserId,
        blog: &str,
        post_id: &str,
    ) -> impl Future<Output = Result<(), TumblrError>> + Send;

    /// How many posts the blog has in total.
    fn total_posts(
        &self,
        user: UserId,
        blog: &str,
    ) -> impl Future<Output = Result<i64, TumblrError>> + Send;
}

/// The real thing: talks to Tumblr over HTTP, using (and refreshing) the user's stored tokens.
#[derive(Clone)]
pub struct HttpTumblr {
    http: Client,
    cfg: Arc<Config>,
    pool: PgPool,
    budget: BudgetKeeper,
}

impl HttpTumblr {
    /// By default every call is only *counted* (what the web process wants). The worker uses
    /// [`HttpTumblr::with_budget`] to switch on enforcement.
    pub fn new(http: Client, cfg: Arc<Config>, pool: PgPool) -> Self {
        let budget = BudgetKeeper::RecordOnly(RecordOnlyBudget::new(pool.clone()));
        HttpTumblr {
            http,
            cfg,
            pool,
            budget,
        }
    }

    /// Use a different call budget (the worker passes its enforcing one).
    pub fn with_budget(mut self, budget: BudgetKeeper) -> Self {
        self.budget = budget;
        self
    }
}

/// Should this stored token be replaced before use? Yes if it is about to expire, or if it is
/// the very token Tumblr just rejected.
fn needs_refresh(connection: &StoredConnection, rejected: Option<&SecretString>) -> bool {
    let expiring = connection.expires_at <= time::OffsetDateTime::now_utc() + REFRESH_MARGIN;
    let was_rejected =
        rejected.is_some_and(|r| r.expose_secret() == connection.access_token.expose_secret());
    expiring || was_rejected
}

impl From<BudgetWait> for TumblrError {
    fn from(wait: BudgetWait) -> TumblrError {
        TumblrError::BudgetExhausted {
            retry_at: wait.retry_at,
            reason: format!("{:?}", wait.reason),
        }
    }
}

fn storage_error(err: impl std::fmt::Display) -> TumblrError {
    TumblrError::Storage(err.to_string())
}

impl HttpTumblr {
    /// The access token to use for `user`, refreshing it first if needed. `rejected` is a token
    /// Tumblr has just answered 401 to (if any).
    ///
    /// Refreshing happens while holding a database lock on the user's row, and the check is
    /// repeated after taking the lock: if the web process and the worker both notice an
    /// expiring token, the second one waits, then finds the first one's fresh token and does
    /// not refresh again (which matters because Tumblr may rotate refresh tokens).
    async fn access_token(
        &self,
        user: UserId,
        rejected: Option<&SecretString>,
    ) -> Result<SecretString, TumblrError> {
        let key = &self.cfg.token_key;

        // A cheap look first, without locking anything.
        let current = connections::load(&self.pool, key, user)
            .await
            .map_err(storage_error)?
            .ok_or(TumblrError::Unauthorized)?;
        if current.needs_reauth {
            return Err(TumblrError::Unauthorized);
        }
        if !needs_refresh(&current, rejected) {
            return Ok(current.access_token);
        }

        let mut lock = connections::lock_for_refresh(&self.pool, key, user)
            .await
            .map_err(storage_error)?
            .ok_or(TumblrError::Unauthorized)?;
        let current = lock.connection();
        if current.needs_reauth {
            return Err(TumblrError::Unauthorized);
        }
        if !needs_refresh(current, rejected) {
            // Someone else refreshed while we waited for the lock.
            return Ok(SecretString::from(
                current.access_token.expose_secret().to_string(),
            ));
        }

        // The refresh is a call to Tumblr like any other, so it is counted too. (If we are
        // out of budget, dropping `lock` here rolls back and nothing is lost.)
        self.budget.acquire(Some(user)).await?;
        match oauth::refresh(&self.http, &self.cfg, &current.refresh_token).await {
            Ok(tokens) => {
                lock.save_tokens(&tokens).await.map_err(storage_error)?;
                lock.commit().await.map_err(storage_error)?;
                Ok(tokens.access_token)
            }
            // Tumblr says the refresh token itself is no good (400 invalid_grant, or 401): the
            // user has to log in again.
            Err(TumblrError::Unauthorized) | Err(TumblrError::Api { status: 400, .. }) => {
                lock.mark_needs_reauth().await.map_err(storage_error)?;
                lock.commit().await.map_err(storage_error)?;
                Err(TumblrError::Unauthorized)
            }
            // Anything else (Tumblr down, network trouble) is temporary: dropping `lock` rolls
            // back and the user stays connected.
            Err(other) => Err(other),
        }
    }

    /// Send an authenticated request and decode the JSON answer. `build` makes the request
    /// for a given token. On a 401 we refresh once and retry; a second 401 means the user must
    /// log in again.
    async fn request<T: serde::de::DeserializeOwned>(
        &self,
        user: UserId,
        build: impl Fn(&SecretString) -> reqwest::RequestBuilder,
    ) -> Result<T, TumblrError> {
        let result = self.request_with_retry(user, build).await;
        if matches!(result, Err(TumblrError::RateLimited)) {
            self.budget.note_rate_limited();
        }
        result
    }

    async fn request_with_retry<T: serde::de::DeserializeOwned>(
        &self,
        user: UserId,
        build: impl Fn(&SecretString) -> reqwest::RequestBuilder,
    ) -> Result<T, TumblrError> {
        let token = self.access_token(user, None).await?;
        self.budget.acquire(Some(user)).await?;
        match read_json(build(&token).send().await?).await {
            Err(TumblrError::Unauthorized) => {
                let fresh = self.access_token(user, Some(&token)).await?;
                self.budget.acquire(Some(user)).await?;
                match read_json(build(&fresh).send().await?).await {
                    Err(TumblrError::Unauthorized) => {
                        connections::mark_needs_reauth(&self.pool, user)
                            .await
                            .map_err(storage_error)?;
                        Err(TumblrError::Unauthorized)
                    }
                    other => other,
                }
            }
            other => other,
        }
    }
}

/// A blog's avatar picture, as Tumblr sent it.
pub struct Avatar {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Avatars are small; anything bigger than this is not one.
const MAX_AVATAR_BYTES: usize = 1024 * 1024;

impl HttpTumblr {
    /// `GET /v2/blog/{blog}/avatar/{size}` with the user's token, so blogs that are not
    /// public still give up their picture. Tumblr answers with a redirect to the image, which
    /// `reqwest` follows; it drops the `Authorization` header when the redirect goes to
    /// another host (Tumblr's image servers), so the token is never sent there.
    ///
    /// Only real images come back: whatever else Tumblr sent (an error page, say) is refused,
    /// because this is served from our own address.
    pub async fn avatar(&self, user: UserId, blog: &str, size: u32) -> Result<Avatar, TumblrError> {
        let url = api_url(
            &self.cfg,
            &format!("v2/blog/{}/avatar/{size}", full_blog_name(blog)),
        )?;

        let mut rejected: Option<SecretString> = None;
        for _ in 0..2 {
            let token = self.access_token(user, rejected.as_ref()).await?;
            self.budget.acquire(Some(user)).await?;
            let response = self
                .http
                .get(url.clone())
                .bearer_auth(token.expose_secret())
                .send()
                .await?;
            let status = response.status();
            if status.as_u16() == 401 {
                rejected = Some(token);
                continue;
            }
            if status.as_u16() == 429 {
                self.budget.note_rate_limited();
                return Err(TumblrError::RateLimited);
            }
            if !status.is_success() {
                return Err(TumblrError::Api {
                    status: status.as_u16(),
                    message: "no avatar".to_string(),
                });
            }
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|v| {
                    v.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                })
                .unwrap_or_default();
            if !matches!(
                content_type.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                return Err(TumblrError::Decode(format!(
                    "avatar is not an image ({content_type})"
                )));
            }
            let bytes = response.bytes().await?;
            if bytes.len() > MAX_AVATAR_BYTES {
                return Err(TumblrError::Decode("avatar is too large".to_string()));
            }
            return Ok(Avatar {
                content_type,
                bytes: bytes.to_vec(),
            });
        }
        Err(TumblrError::Unauthorized)
    }
}

impl HttpTumblr {
    /// Does Tumblr give the blog's avatar to someone who is not logged in? Private blogs
    /// refuse (with a 420). If we cannot tell (network trouble), the answer is "yes", so a
    /// blog is never marked private by mistake. No token is sent, so this uses none of the
    /// user's access.
    pub async fn avatar_is_public(&self, blog: &str) -> bool {
        let Ok(url) = api_url(
            &self.cfg,
            &format!("v2/blog/{}/avatar/96", full_blog_name(blog)),
        ) else {
            return true;
        };
        match self.http.get(url).send().await {
            Ok(response) => response.status().is_success(),
            Err(_) => true,
        }
    }
}

impl TumblrApi for HttpTumblr {
    async fn user_info(&self, user: UserId) -> Result<UserInfo, TumblrError> {
        let url = api_url(&self.cfg, "v2/user/info")?;
        let parsed: Envelope<UserInfoResponse> = self
            .request(user, |token| {
                self.http
                    .get(url.clone())
                    .bearer_auth(token.expose_secret())
            })
            .await?;
        Ok(parsed.into())
    }

    async fn posts(
        &self,
        user: UserId,
        blog: &str,
        query: &PostsQuery,
    ) -> Result<PostsPage, TumblrError> {
        let url = api_url(
            &self.cfg,
            &format!("v2/blog/{}/posts", full_blog_name(blog)),
        )?;
        let mut params: Vec<(&str, String)> = vec![("limit", query.limit.to_string())];
        if let Some(before) = query.before {
            params.push(("before", before.to_string()));
        }
        if let Some(page_number) = &query.page_number {
            params.push(("page_number", page_number.clone()));
        }
        if let Some(tag) = &query.tag {
            params.push(("tag", tag.clone()));
        }

        let parsed: Envelope<PostsResponse> = self
            .request(user, |token| {
                self.http
                    .get(url.clone())
                    .query(&params)
                    .bearer_auth(token.expose_secret())
            })
            .await?;

        let next_page_number = parsed
            .response
            .links
            .and_then(|links| links.next)
            .and_then(|next| next.query_params.page_number)
            .map(|value| match value {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            });
        Ok(PostsPage {
            posts: parsed.response.posts,
            next_page_number,
        })
    }

    async fn total_posts(&self, user: UserId, blog: &str) -> Result<i64, TumblrError> {
        // Ask for a single post; the answer also says how many posts the blog has.
        let url = api_url(
            &self.cfg,
            &format!("v2/blog/{}/posts", full_blog_name(blog)),
        )?;
        let parsed: Envelope<PostsResponse> = self
            .request(user, |token| {
                self.http
                    .get(url.clone())
                    .query(&[("limit", "1")])
                    .bearer_auth(token.expose_secret())
            })
            .await?;
        parsed
            .response
            .total_posts
            .ok_or_else(|| TumblrError::Decode("response has no total_posts".to_string()))
    }

    async fn make_private(
        &self,
        user: UserId,
        blog: &str,
        post_id: &str,
    ) -> Result<(), TumblrError> {
        self.set_state(user, blog, post_id, "private").await
    }

    async fn make_published(
        &self,
        user: UserId,
        blog: &str,
        post_id: &str,
    ) -> Result<(), TumblrError> {
        self.set_state(user, blog, post_id, "published").await
    }
}

impl HttpTumblr {
    /// Change a post's state with Tumblr's older "legacy" edit endpoint, which takes a
    /// simple form.
    async fn set_state(
        &self,
        user: UserId,
        blog: &str,
        post_id: &str,
        state: &str,
    ) -> Result<(), TumblrError> {
        let url = api_url(
            &self.cfg,
            &format!("v2/blog/{}/post/edit", full_blog_name(blog)),
        )?;
        let form = [("id", post_id), ("state", state)];
        let _ignored: serde_json::Value = self
            .request(user, |token| {
                self.http
                    .post(url.clone())
                    .form(&form)
                    .bearer_auth(token.expose_secret())
            })
            .await?;
        Ok(())
    }
}

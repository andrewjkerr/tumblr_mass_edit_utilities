//! Talking to Tumblr's API.

use reqwest::Client;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::config::Config;
use crate::tumblr::error::TumblrError;
use crate::tumblr::types::{BlogInfo, UserInfo};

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

/// `GET /v2/user/info`: who the token belongs to and which blogs they have.
pub async fn fetch_user_info(
    http: &Client,
    cfg: &Config,
    access_token: &SecretString,
) -> Result<UserInfo, TumblrError> {
    let url = cfg
        .tumblr_api_base
        .join("v2/user/info")
        .map_err(|e| TumblrError::Decode(e.to_string()))?;
    let response = http
        .get(url)
        .bearer_auth(access_token.expose_secret())
        .send()
        .await?;
    let parsed: Envelope<UserInfoResponse> = read_json(response).await?;

    Ok(UserInfo {
        name: parsed.response.user.name,
        blogs: parsed
            .response
            .user
            .blogs
            .into_iter()
            .map(|b| BlogInfo {
                name: b.name,
                url: b.url,
                primary: b.primary,
            })
            .collect(),
    })
}

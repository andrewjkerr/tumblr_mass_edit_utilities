//! The OAuth 2.0 "authorization code" flow with Tumblr, written by hand on purpose: it is
//! only a redirect and two HTTP calls, and it is worth seeing what they are.

use reqwest::Client;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use url::Url;

use crate::config::Config;
use crate::tumblr::client::read_json;
use crate::tumblr::error::TumblrError;
use crate::tumblr::types::TokenSet;

pub const SCOPES: &str = "basic write offline_access";

/// The Tumblr page where the user approves access. `state` is a random value we also keep in
/// the user's session; Tumblr hands it back so we can tell the callback is really answering
/// *our* request. `pkce_challenge` (optional) is a hash of a secret only we know.
pub fn authorize_url(cfg: &Config, state: &str, pkce_challenge: Option<&str>) -> Url {
    let mut url = cfg.tumblr_authorize_url.clone();
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("client_id", &cfg.tumblr_client_id);
        query.append_pair("response_type", "code");
        query.append_pair("scope", SCOPES);
        query.append_pair("state", state);
        query.append_pair("redirect_uri", &cfg.redirect_uri());
        if let Some(challenge) = pkce_challenge {
            query.append_pair("code_challenge", challenge);
            query.append_pair("code_challenge_method", "S256");
        }
    }
    url
}

/// Trade the one-time `code` from the redirect for tokens.
pub async fn exchange_code(
    http: &Client,
    cfg: &Config,
    code: &str,
    pkce_verifier: Option<&str>,
) -> Result<TokenSet, TumblrError> {
    let redirect_uri = cfg.redirect_uri();
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri.as_str()),
    ];
    if let Some(verifier) = pkce_verifier {
        form.push(("code_verifier", verifier));
    }
    request_tokens(http, cfg, form).await
}

/// Trade a refresh token for a new access token.
pub async fn refresh(
    http: &Client,
    cfg: &Config,
    refresh_token: &SecretString,
) -> Result<TokenSet, TumblrError> {
    let form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.expose_secret()),
    ];
    request_tokens(http, cfg, form).await
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: i64,
}

/// Both grants hit the same endpoint; they differ only in the form fields. We add the
/// client credentials here.
async fn request_tokens(
    http: &Client,
    cfg: &Config,
    mut form: Vec<(&str, &str)>,
) -> Result<TokenSet, TumblrError> {
    form.push(("client_id", &cfg.tumblr_client_id));
    form.push(("client_secret", cfg.tumblr_client_secret.expose_secret()));

    let url = cfg
        .tumblr_api_base
        .join("v2/oauth2/token")
        .map_err(|e| TumblrError::Decode(e.to_string()))?;
    let response = http.post(url).form(&form).send().await?;
    let parsed: TokenResponse = read_json(response).await?;

    Ok(TokenSet {
        access_token: SecretString::from(parsed.access_token),
        refresh_token: parsed.refresh_token.map(SecretString::from),
        expires_in_secs: parsed.expires_in,
    })
}

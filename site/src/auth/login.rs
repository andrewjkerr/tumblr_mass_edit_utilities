//! The "Log in with Tumblr" routes.
//!
//! 1. `/auth/login` sends the browser to Tumblr, remembering a random `state` in the session.
//! 2. Tumblr sends the browser back to `/auth/callback?code=...&state=...`.
//! 3. We check `state`, trade `code` for tokens, ask Tumblr who the user is, check the invite
//!    list, and start a logged-in session.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tower_sessions::Session;

use crate::auth::{allowlist, csrf, random_token, session as auth_session};
use crate::db::{api_calls, connections, users};
use crate::jobs::queue;
use crate::tumblr::{client, oauth};
use crate::web::AppState;
use crate::web::pages::error_page;

const OAUTH_STATE_KEY: &str = "oauth_state";
const OAUTH_VERIFIER_KEY: &str = "oauth_verifier";

/// Login talks to Tumblr before we know who the user is, so these calls are counted against
/// the site's total only.
async fn record_call(state: &AppState) {
    if let Err(err) = api_calls::record(&state.pool, None).await {
        tracing::error!(%err, "could not record an API call");
    }
}

fn server_error() -> Response {
    error_page(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong",
        "Nothing was changed. Try again in a moment.",
    )
}

pub async fn login(State(state): State<AppState>, session: Session) -> Response {
    let oauth_state = random_token();

    // PKCE: we keep a random "verifier" and send Tumblr only its SHA-256 hash. Later we prove
    // we are the same party by revealing the verifier.
    let (verifier, challenge) = if state.config.use_pkce {
        let verifier = random_token();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        (Some(verifier), Some(challenge))
    } else {
        (None, None)
    };

    let stored = async {
        session.insert(OAUTH_STATE_KEY, &oauth_state).await?;
        if let Some(verifier) = &verifier {
            session.insert(OAUTH_VERIFIER_KEY, verifier).await?;
        }
        Ok::<(), tower_sessions::session::Error>(())
    }
    .await;
    if let Err(err) = stored {
        tracing::error!(%err, "could not store oauth state in session");
        return server_error();
    }

    let url = oauth::authorize_url(&state.config, &oauth_state, challenge.as_deref());
    Redirect::to(url.as_str()).into_response()
}

#[derive(Deserialize)]
pub struct CallbackParams {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

pub async fn callback(
    State(state): State<AppState>,
    session: Session,
    Query(params): Query<CallbackParams>,
) -> Response {
    let bad_request =
        |message: &str| error_page(StatusCode::BAD_REQUEST, "Login didn't finish", message);

    // `remove` takes the value out of the session: a `state` can be used only once.
    let (stored_state, verifier) = match (
        session.remove::<String>(OAUTH_STATE_KEY).await,
        session.remove::<String>(OAUTH_VERIFIER_KEY).await,
    ) {
        (Ok(state), Ok(verifier)) => (state, verifier),
        _ => return server_error(),
    };
    let state_matches = match (&stored_state, &params.state) {
        (Some(expected), Some(got)) => csrf::secure_eq(expected, got),
        _ => false,
    };
    if !state_matches {
        return bad_request(
            "That login link expired or isn't valid. Log in again from the home page.",
        );
    }

    if params.error.is_some() {
        return bad_request("You didn't approve access on Tumblr. Log in again when you're ready.");
    }
    let Some(code) = params.code else {
        return bad_request("Tumblr didn't send back a login code. Log in again.");
    };

    let bad_gateway = || {
        error_page(
            StatusCode::BAD_GATEWAY,
            "Login didn't finish",
            "Tumblr didn't accept the login. Try again, and if it keeps failing, Tumblr may be having problems.",
        )
    };

    record_call(&state).await;
    let tokens =
        match oauth::exchange_code(&state.http, &state.config, &code, verifier.as_deref()).await {
            Ok(tokens) => tokens,
            Err(err) => {
                tracing::warn!(%err, "token exchange failed");
                return bad_gateway();
            }
        };
    record_call(&state).await;
    let info = match client::fetch_user_info(&state.http, &state.config, &tokens.access_token).await
    {
        Ok(info) => info,
        Err(err) => {
            tracing::warn!(%err, "user info request failed");
            return bad_gateway();
        }
    };

    if !allowlist::is_allowed(&state.config, &info.name) {
        tracing::info!(name = %info.name, "login refused: not on the allow-list");
        return error_page(
            StatusCode::FORBIDDEN,
            "Invite only",
            "Your Tumblr account isn't on the invite list. Ask the site owner to add it.",
        );
    }

    let user = match users::upsert_with_blogs(&state.pool, &info.name, &info.blogs).await {
        Ok(user) => user,
        Err(err) => {
            tracing::error!(%err, "could not save user");
            return server_error();
        }
    };
    if let Err(err) =
        connections::save(&state.pool, &state.config.token_key, user.id, &tokens).await
    {
        tracing::error!(%err, "could not save tokens");
        return server_error();
    }
    // They are connected again, so any job that was waiting for that can carry on.
    if let Err(err) = queue::requeue_needs_reauth(&state.pool, user.id).await {
        tracing::error!(%err, "could not requeue jobs after login");
    }
    if let Err(err) = auth_session::login(&session, user.id).await {
        tracing::error!(%err, "could not start session");
        return server_error();
    }

    Redirect::to("/dashboard").into_response()
}

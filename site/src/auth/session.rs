//! Sessions: who is logged in. The session data lives in Postgres; the browser holds only a
//! signed cookie containing a random session ID.

use axum::extract::{Form, FromRequestParts};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Redirect, Response};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use sqlx::PgPool;
use tower_sessions::cookie::time::Duration;
use tower_sessions::cookie::{Key, SameSite};
use tower_sessions::service::SignedCookie;
use tower_sessions::{Expiry, Session, SessionManagerLayer};
use tower_sessions_sqlx_store::PostgresStore;
use uuid::Uuid;

use crate::auth::csrf;
use crate::db::users;
use crate::web::AppState;

const USER_ID_KEY: &str = "user_id";

/// The middleware that loads the session before each request and saves it afterwards.
pub fn layer(
    pool: &PgPool,
    secret: &SecretString,
) -> SessionManagerLayer<PostgresStore, SignedCookie> {
    let key = Key::derive_from(secret.expose_secret().as_bytes());
    SessionManagerLayer::new(PostgresStore::new(pool.clone()))
        // The `__Host-` prefix makes browsers insist on Secure + Path=/ + no Domain.
        .with_name("__Host-session")
        .with_secure(true)
        .with_http_only(true)
        // Lax (not Strict) so the cookie is still sent when Tumblr redirects the user back to us.
        .with_same_site(SameSite::Lax)
        .with_path("/")
        .with_expiry(Expiry::OnInactivity(Duration::days(7)))
        .with_signed(key)
}

/// Mark the session as belonging to `user_id`. The session ID is replaced first, so an ID an
/// attacker may have planted before login is useless afterwards ("session fixation").
pub async fn login(session: &Session, user_id: Uuid) -> Result<(), tower_sessions::session::Error> {
    session.cycle_id().await?;
    session.insert(USER_ID_KEY, user_id).await
}

/// The ID of the logged-in user, if this session has one. (Does not check that the account
/// still exists; [`CurrentUser`] does.)
pub async fn logged_in_user_id(session: &Session) -> Option<Uuid> {
    session.get::<Uuid>(USER_ID_KEY).await.ok().flatten()
}

/// An axum "extractor": add `user: CurrentUser` to a handler's arguments and axum runs this
/// first. Anonymous visitors are redirected to the home page and the handler never runs.
pub struct CurrentUser {
    pub id: Uuid,
    pub tumblr_name: String,
}

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = Redirect;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Redirect> {
        let to_home = || Redirect::to("/");
        let session = Session::from_request_parts(parts, state)
            .await
            .map_err(|_| to_home())?;
        let user_id = session
            .get::<Uuid>(USER_ID_KEY)
            .await
            .map_err(|err| {
                tracing::error!(%err, "could not read session");
                to_home()
            })?
            .ok_or_else(to_home)?;
        // Look the user up every time, so a deleted account stops working immediately.
        let user = users::find(&state.pool, user_id)
            .await
            .map_err(|err| {
                tracing::error!(%err, "could not load user");
                to_home()
            })?
            .ok_or_else(to_home)?;
        Ok(CurrentUser {
            id: user.id,
            tumblr_name: user.tumblr_name,
        })
    }
}

#[derive(Deserialize)]
pub struct LogoutForm {
    #[serde(default)]
    csrf: String,
}

pub async fn logout(session: Session, Form(form): Form<LogoutForm>) -> Response {
    if let Err(status) = csrf::verify(&session, &form.csrf).await {
        return crate::web::pages::csrf_rejected(status);
    }
    // `flush` deletes the session from the database and clears the cookie.
    if let Err(err) = session.flush().await {
        tracing::error!(%err, "could not destroy session");
    }
    Redirect::to("/").into_response()
}

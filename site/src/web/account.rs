//! Deleting your own data.

use askama::Template;
use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use tower_sessions::Session;

use crate::auth::csrf;
use crate::auth::session::CurrentUser;
use crate::db::{jobs, users};
use crate::jobs::queue;
use crate::web::AppState;
use crate::web::pages::{error_page, render};

#[derive(Template)]
#[template(path = "account_deleted.html")]
pub struct AccountDeletedTemplate;

#[derive(Deserialize)]
pub struct DeleteForm {
    #[serde(default)]
    csrf: String,
    /// The user types their own Tumblr username to confirm.
    #[serde(default)]
    confirm: String,
}

/// Delete the user and everything of theirs, then end their session.
pub async fn delete(
    user: CurrentUser,
    session: Session,
    State(state): State<AppState>,
    Form(form): Form<DeleteForm>,
) -> Response {
    if let Err(status) = csrf::verify(&session, &form.csrf).await {
        return crate::web::pages::csrf_rejected(status);
    }
    if !form.confirm.trim().eq_ignore_ascii_case(&user.tumblr_name) {
        return error_page(
            StatusCode::BAD_REQUEST,
            "Username didn't match",
            "Nothing was deleted. Type your Tumblr username exactly as shown, then try again.",
        );
    }

    // Ask a running job to stop first, so it does not carry on editing posts for an account
    // that is about to disappear.
    match jobs::active_for_user(&state.pool, user.id).await {
        Ok(Some(job)) => {
            if let Err(err) = queue::cancel(&state.pool, user.id, job.id).await {
                tracing::error!(%err, "could not cancel job before deleting account");
            }
        }
        Ok(None) => {}
        Err(err) => tracing::error!(%err, "could not look up job before deleting account"),
    }

    // Deleting the user row removes their blogs, tokens, jobs and change logs with it.
    if let Err(err) = users::delete(&state.pool, user.id).await {
        tracing::error!(%err, "could not delete account");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Err(err) = session.flush().await {
        tracing::error!(%err, "could not destroy session");
    }
    render(AccountDeletedTemplate)
}

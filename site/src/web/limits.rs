//! Request hardening: a cap on request body size and a per-address limit on login attempts.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

use crate::web::pages::error_page;

/// No request body may be bigger than this (the forms here are tiny).
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// Login-related requests allowed per address per minute.
pub const LOGIN_REQUESTS_PER_MINUTE: u32 = 10;

pub struct LoginLimiter {
    limiter: DefaultKeyedRateLimiter<IpAddr>,
    trust_forwarded_for: bool,
}

impl LoginLimiter {
    pub fn new(trust_forwarded_for: bool) -> Self {
        let per_minute = NonZeroU32::new(LOGIN_REQUESTS_PER_MINUTE).expect("not zero");
        LoginLimiter {
            limiter: RateLimiter::keyed(Quota::per_minute(per_minute)),
            trust_forwarded_for,
        }
    }
}

/// The address a request came from. Behind a proxy we trust, that is the *last* entry of
/// `X-Forwarded-For` (the one our own proxy appended; anything earlier was written by the
/// client and can be faked). Otherwise it is the other end of the connection.
fn client_ip(request: &Request, trust_forwarded_for: bool) -> IpAddr {
    if trust_forwarded_for
        && let Some(ip) = request
            .headers()
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.rsplit(',').next())
            .and_then(|last| last.trim().parse().ok())
    {
        return ip;
    }
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
        // Only happens in tests, which call the router directly with no connection.
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
}

/// Middleware: applies the login limit to `/auth/login` and `/auth/callback` only.
pub async fn limit_login(
    State(limiter): State<Arc<LoginLimiter>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path != "/auth/login" && path != "/auth/callback" {
        return next.run(request).await;
    }

    let ip = client_ip(&request, limiter.trust_forwarded_for);
    // Forget addresses that have not been seen for a while so the table cannot grow forever.
    if limiter.limiter.len() > 10_000 {
        limiter.limiter.retain_recent();
    }
    if limiter.limiter.check_key(&ip).is_err() {
        let mut response = error_page(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many login attempts",
            "Wait a minute, then try again.",
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return response;
    }
    next.run(request).await
}

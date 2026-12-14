//! Limits on how much one caller can ask of the server.
//!
//! - **Per caller, per minute** (`RATE_LIMIT_PER_MINUTE`, default 120): every
//!   `/api` request counts against the authenticated user; the public Shopify
//!   routes (`/auth/shopify/*`) count against the client's IP address. Past
//!   the allowance the answer is 429 until the minute is over.
//! - **A deadline** for every `/api` request (`REQUEST_DEADLINE_SECONDS`,
//!   default 90): marketplace calls inside it stop retrying and paging in
//!   time to answer what was fetched (`complete: false`), before the caller
//!   (Frappe waits 100 s) gives up. A month of Flipkart orders, with their
//!   details and returns, takes about 30 s.
//!
//! The whole server also has a cap on requests worked on at once and a hard
//! timeout (see `main`).

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{auth::AuthUser, error::ApiError, marketplace::http, state::AppState};

/// Requests counted per key in the current one-minute window.
struct Windows {
    counts: HashMap<String, (Instant, u32)>,
}

static WINDOWS: LazyLock<Mutex<Windows>> = LazyLock::new(|| {
    Mutex::new(Windows {
        counts: HashMap::new(),
    })
});

const WINDOW: Duration = Duration::from_secs(60);

/// Count one request for `key`; `false` if it is over `limit` this minute.
fn allow(key: &str, limit: u32, now: Instant) -> bool {
    let mut windows = WINDOWS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Forget finished windows now and then, so the map stays small.
    if windows.counts.len() > 10_000 {
        windows
            .counts
            .retain(|_, (started, _)| now.duration_since(*started) < WINDOW);
    }
    let entry = windows.counts.entry(key.to_string()).or_insert((now, 0));
    if now.duration_since(entry.0) >= WINDOW {
        *entry = (now, 0);
    }
    entry.1 = entry.1.saturating_add(1);
    entry.1 <= limit
}

/// Middleware for `/api`, after authentication: the per-user allowance.
pub async fn per_user(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let key = request
        .extensions()
        .get::<AuthUser>()
        .map(|user| format!("user:{}", user.user_id));
    if let Some(key) = key
        && !allow(&key, state.config.rate_limit_per_minute, Instant::now())
    {
        tracing::warn!("rate limit: {key} made too many requests this minute");
        return ApiError::RateLimited.into_response();
    }
    next.run(request).await
}

/// Middleware for the public Shopify routes: the per-IP allowance.
pub async fn per_ip(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string());
    if let Some(ip) = ip
        && !allow(
            &format!("ip:{ip}"),
            state.config.rate_limit_per_minute,
            Instant::now(),
        )
    {
        tracing::warn!("rate limit: {ip} made too many requests this minute");
        return ApiError::RateLimited.into_response();
    }
    next.run(request).await
}

/// Middleware for `/api`: the request's deadline (see `http::with_deadline`).
pub async fn deadline(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let deadline = Instant::now() + state.config.request_deadline;
    http::with_deadline(deadline, next.run(request)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_allowance_resets_each_minute_and_is_per_key() {
        let start = Instant::now();
        let key = "test:the_allowance_resets";
        assert!(allow(key, 2, start));
        assert!(allow(key, 2, start));
        assert!(!allow(key, 2, start));
        // Another caller has their own allowance.
        assert!(allow("test:someone_else", 2, start));
        // A minute later it starts again.
        assert!(allow(key, 2, start + WINDOW));
    }
}

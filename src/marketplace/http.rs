//! Calling a marketplace, with retries for failures that are worth a second
//! try.
//!
//! ```text
//! What went wrong              Retried?
//! could not connect            yes: the request never reached the marketplace
//! timed out                    yes (reads only)
//! 429 Too Many Requests        yes (reads only), after Retry-After or 1 s, 2 s, ...
//! 500, 502, 503, 504           yes (reads only)
//! anything else (400, 401...)  no: it would fail the same way again; the
//!                              marketplace modules handle 401 themselves
//! ```
//!
//! Every attempt together stays within a time budget, so a caller such as
//! Frappe (which waits 30 s by default) gets an answer in time. The budget
//! is also cut short by the API request's deadline (`with_deadline`), which
//! the paging loops check to stop early and answer what they have. When the
//! retries run out, the answer is a plain message ("Amazon is busy ...")
//! instead of the raw status.
//!
//! Waits between attempts carry a little randomness (jitter), so many
//! requests that failed together do not all come back at the same instant.

use std::{
    future::Future,
    time::{Duration, Instant},
};

use reqwest::{RequestBuilder, Response, StatusCode, header::RETRY_AFTER};
use serde_json::Value;

use super::{request_log, upstream};
use crate::error::ApiError;

/// How hard to try.
#[derive(Clone, Copy, Debug)]
pub struct Retry {
    /// Attempts in all, the first one included.
    pub attempts: u32,
    /// The wait before the second attempt; it doubles for each one after.
    pub first_delay: Duration,
    /// All attempts and waits together end within this.
    pub budget: Duration,
    /// The most one attempt may take.
    pub attempt_timeout: Duration,
    /// Retry timeouts, 429 and 5xx. Off for requests that must not run
    /// twice once they reached the marketplace.
    pub responses: bool,
}

/// For reading orders: repeating a read changes nothing.
pub const READS: Retry = Retry {
    attempts: 3,
    first_delay: Duration::from_secs(1),
    budget: Duration::from_secs(25),
    attempt_timeout: Duration::from_secs(15),
    responses: true,
};

/// For requests that must not be repeated once they reached the
/// marketplace, such as exchanging a one-time code or a rotating refresh
/// token: only a failure to connect is retried.
pub const ONCE: Retry = Retry {
    attempts: 2,
    first_delay: Duration::from_secs(1),
    budget: Duration::from_secs(25),
    attempt_timeout: Duration::from_secs(30),
    responses: false,
};

tokio::task_local! {
    /// When the API request being served must be answered.
    static DEADLINE: Instant;
}

/// Run `work` with a deadline: requests sent inside it stop retrying, and
/// paging loops stop fetching (see `out_of_time`), in time to answer.
pub async fn with_deadline<F: Future>(deadline: Instant, work: F) -> F::Output {
    DEADLINE.scope(deadline, work).await
}

/// Time left before the deadline; `None` when there is no deadline (a
/// terminal command).
pub fn time_left() -> Option<Duration> {
    DEADLINE
        .try_with(|deadline| deadline.saturating_duration_since(Instant::now()))
        .ok()
}

/// Too little time left for another page: stop and answer what was fetched.
pub fn out_of_time() -> bool {
    time_left().is_some_and(|left| left < Duration::from_secs(3))
}

/// The HTTP client every marketplace call goes through.
///
/// - A connection that is not open within 5 seconds is given up (and the
///   request retried), instead of waiting out the whole attempt: on a lossy
///   network a lost connection then costs 5 seconds, not 15.
/// - Idle connections are closed after 30 seconds and kept alive meanwhile,
///   so a request never goes out on a connection a router dropped silently.
/// - Redirects are never followed: reqwest would carry headers such as
///   `x-amz-access-token` or `X-Shopify-Access-Token` to the new address.
///   No marketplace API we call redirects.
/// - In production (`https_only`), nothing is ever sent over plain http.
pub fn client(https_only: bool) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .https_only(https_only)
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(15))
        .build()
}

/// Send a read request (see `READS`) and return the status with the body
/// parsed as JSON (`Value::Null` if the body is empty or not JSON).
pub async fn send(
    marketplace: &str,
    request: RequestBuilder,
) -> Result<(StatusCode, Value), ApiError> {
    send_with(marketplace, request, READS).await
}

/// Send a request that must not run twice (see `ONCE`).
pub async fn send_once(
    marketplace: &str,
    request: RequestBuilder,
) -> Result<(StatusCode, Value), ApiError> {
    send_with(marketplace, request, ONCE).await
}

pub async fn send_with(
    marketplace: &str,
    request: RequestBuilder,
    retry: Retry,
) -> Result<(StatusCode, Value), ApiError> {
    let (client, request) = request.build_split();
    let request = request.map_err(|err| {
        tracing::error!(
            "{marketplace}: could not build the request: {}",
            err.without_url()
        );
        upstream(marketplace, "could not build the request")
    })?;
    // What was sent, masked, for the request log.
    let sent = request_log::Sent::of(&request);

    let start = Instant::now();
    // The retry budget, shortened by the request's deadline.
    let budget = time_left().map_or(retry.budget, |left| retry.budget.min(left));
    let mut attempt = 1;
    let mut original = Some(request);
    loop {
        // A request whose body cannot be copied can only be sent once.
        let request = original.take().expect("kept for every repeat");
        let (mut this, can_repeat) = match request.try_clone() {
            Some(copy) => {
                original = Some(request);
                (copy, true)
            }
            None => (request, false),
        };
        // No attempt runs past the budget, whichever kind of request.
        let left = budget.saturating_sub(start.elapsed());
        let limit = this.timeout().copied().unwrap_or(retry.attempt_timeout);
        *this.timeout_mut() = Some(limit.min(retry.attempt_timeout).min(left));
        let more = can_repeat && attempt < retry.attempts;
        let wait = jitter(backoff(retry, attempt));
        let fits = |wait: Duration| {
            start
                .elapsed()
                .checked_add(wait)
                .is_some_and(|total| total < budget)
        };
        let sent_at = Instant::now();

        match client.execute(this).await {
            Err(err) => {
                let err = err.without_url();
                request_log::record(
                    marketplace,
                    &sent,
                    attempt,
                    sent_at.elapsed(),
                    request_log::Outcome::Failed(describe(&err)),
                )
                .await;
                let again = more
                    && fits(wait)
                    && (err.is_connect() || (retry.responses && err.is_timeout()));
                if again {
                    let why = if err.is_connect() {
                        "could not connect"
                    } else {
                        "timed out"
                    };
                    warn(marketplace, why, wait, attempt, retry.attempts);
                    tokio::time::sleep(wait).await;
                    attempt += 1;
                    continue;
                }
                // `without_url`: a URL can carry identifiers we do not want in logs.
                tracing::error!("{marketplace}: request failed: {}", describe(&err));
                let message = if err.is_timeout() {
                    "did not answer in time; try again in a minute"
                } else {
                    "could not reach the marketplace"
                };
                return Err(upstream(marketplace, message));
            }
            Ok(response) => {
                let status = response.status();
                // The marketplace may say how long to wait.
                let asked = retry_after(&response);
                let headers = response.headers().clone();
                let text = match read_limited(response).await {
                    Ok(text) => text,
                    Err(err) => {
                        let err = err.without_url();
                        request_log::record(
                            marketplace,
                            &sent,
                            attempt,
                            sent_at.elapsed(),
                            request_log::Outcome::Failed(format!(
                                "HTTP {status}; reading the answer failed: {}",
                                describe(&err)
                            )),
                        )
                        .await;
                        // The answer stalled halfway: a read can be asked again.
                        if retry.responses && err.is_timeout() && more && fits(wait) {
                            warn(
                                marketplace,
                                "the answer stalled",
                                wait,
                                attempt,
                                retry.attempts,
                            );
                            tokio::time::sleep(wait).await;
                            attempt += 1;
                            continue;
                        }
                        tracing::error!("{marketplace}: reading the response failed: {err}");
                        return Err(upstream(
                            marketplace,
                            "the marketplace sent an unreadable response",
                        ));
                    }
                };
                request_log::record(
                    marketplace,
                    &sent,
                    attempt,
                    sent_at.elapsed(),
                    request_log::Outcome::Answer {
                        status: status.as_u16(),
                        headers: &headers,
                        body: &text,
                    },
                )
                .await;
                if retry.responses && worth_retrying(status) {
                    let wait = asked.unwrap_or(wait);
                    if more && fits(wait) {
                        warn(marketplace, status.as_str(), wait, attempt, retry.attempts);
                        tokio::time::sleep(wait).await;
                        attempt += 1;
                        continue;
                    }
                    tracing::error!("{marketplace}: HTTP {status} after {attempt} attempt(s)");
                    return Err(upstream(marketplace, gave_up(status, asked)));
                }
                return Ok((status, serde_json::from_str(&text).unwrap_or(Value::Null)));
            }
        }
    }
}

/// The most of an answer that is read. Real order pages are far smaller; a
/// bigger answer is refused instead of filling the server's memory.
const MAX_BODY: usize = 32 * 1024 * 1024;

/// The answer as text, read piece by piece and refused past `MAX_BODY`.
async fn read_limited(mut response: Response) -> Result<String, reqwest::Error> {
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_BODY {
            tracing::error!("the answer is larger than {MAX_BODY} bytes; cut off");
            body.extend_from_slice(&chunk[..MAX_BODY - body.len()]);
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn worth_retrying(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

/// 1 s, 2 s, 4 s, ... (with `first_delay` 1 s).
fn backoff(retry: Retry, attempt: u32) -> Duration {
    retry
        .first_delay
        .checked_mul(2u32.saturating_pow(attempt.saturating_sub(1)))
        .unwrap_or(Duration::MAX)
}

/// Up to a quarter more than `wait`, at random.
fn jitter(wait: Duration) -> Duration {
    let mut byte = [0u8; 1];
    let _ = getrandom::fill(&mut byte);
    let extra = wait
        .checked_mul(u32::from(byte[0]))
        .unwrap_or(Duration::MAX)
        / (255 * 4);
    wait.saturating_add(extra)
}

/// The longest `Retry-After` taken as asked; anything longer counts as this
/// (and is far past any retry budget, so the call gives up with a message).
const MAX_RETRY_AFTER: f64 = 24.0 * 3600.0;

/// `Retry-After`, if the marketplace sent one: seconds ("30") or an HTTP
/// date ("Wed, 09 Dec 2026 10:00:00 GMT").
fn retry_after(response: &Response) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    retry_after_value(value, std::time::SystemTime::now())
}

fn retry_after_value(value: &str, now: std::time::SystemTime) -> Option<Duration> {
    let value = value.trim();
    let seconds: f64 = match value.parse() {
        Ok(seconds) => seconds,
        Err(_) => {
            let at = httpdate::parse_http_date(value).ok()?;
            at.duration_since(now).unwrap_or_default().as_secs_f64()
        }
    };
    // A huge or odd value must not crash the server (Duration::from_secs_f64
    // panics past its range), so it is capped first.
    (seconds.is_finite() && seconds >= 0.0)
        .then(|| Duration::from_secs_f64(seconds.min(MAX_RETRY_AFTER)))
}

fn gave_up(status: StatusCode, asked: Option<Duration>) -> String {
    if status == StatusCode::TOO_MANY_REQUESTS {
        let seconds = asked.map_or(60, |wait| wait.as_secs().max(1));
        format!(
            "too many requests for now (the marketplace limits how often orders can be \
             fetched); try again in about {seconds} seconds"
        )
    } else {
        format!(
            "the marketplace is having a temporary problem (HTTP {}); try again in a minute",
            status.as_u16()
        )
    }
}

fn warn(marketplace: &str, why: &str, wait: Duration, attempt: u32, attempts: u32) {
    tracing::warn!(
        "{marketplace}: {why}; trying again in {:.1}s (attempt {} of {attempts})",
        wait.as_secs_f64(),
        attempt + 1
    );
}

/// An error with its underlying causes ("error sending request: timed out"),
/// because the first line alone rarely says what went wrong.
fn describe(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut cause = err.source();
    while let Some(inner) = cause {
        text.push_str(&format!(": {inner}"));
        cause = inner.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    use axum::{Json, Router, http::HeaderMap, routing::get};
    use serde_json::json;

    use super::*;

    /// Quick enough for tests.
    const FAST: Retry = Retry {
        attempts: 3,
        first_delay: Duration::from_millis(10),
        budget: Duration::from_secs(3),
        attempt_timeout: Duration::from_millis(300),
        responses: true,
    };

    /// A server that answers `failures` times with `status` (and the given
    /// headers), then with 200 `{"ok": true}`. Returns its address and the
    /// number of requests it got.
    async fn flaky(
        status: StatusCode,
        failures: u32,
        headers: &'static [(&'static str, &'static str)],
    ) -> (String, Arc<AtomicU32>) {
        let hits = Arc::new(AtomicU32::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/",
            get(move || {
                let counter = counter.clone();
                async move {
                    let n = counter.fetch_add(1, Ordering::SeqCst);
                    let mut map = HeaderMap::new();
                    if n < failures {
                        for (name, value) in headers {
                            map.insert(*name, value.parse().unwrap());
                        }
                        (status, map, Json(json!({ "error": "busy" })))
                    } else {
                        (StatusCode::OK, map, Json(json!({ "ok": true })))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/"), hits)
    }

    #[tokio::test]
    async fn a_busy_marketplace_is_tried_again() {
        let (url, hits) = flaky(StatusCode::SERVICE_UNAVAILABLE, 2, &[]).await;
        let request = reqwest::Client::new().get(&url);
        let (status, body) = send_with("test", request, FAST).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["ok"], true);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn too_many_requests_waits_as_asked() {
        let (url, hits) = flaky(StatusCode::TOO_MANY_REQUESTS, 1, &[("retry-after", "0.2")]).await;
        let started = Instant::now();
        let request = reqwest::Client::new().get(&url);
        let (status, _) = send_with("test", request, FAST).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(started.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test]
    async fn giving_up_says_why_in_plain_words() {
        let (url, hits) = flaky(StatusCode::BAD_GATEWAY, 10, &[]).await;
        let request = reqwest::Client::new().get(&url);
        let err = send_with("test", request, FAST).await.unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert!(format!("{err:?}").contains("temporary problem (HTTP 502)"));

        // Asked to wait longer than the budget allows: no wait, a clear answer.
        let (url, hits) = flaky(StatusCode::TOO_MANY_REQUESTS, 10, &[("retry-after", "120")]).await;
        let request = reqwest::Client::new().get(&url);
        let err = send_with("test", request, FAST).await.unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(format!("{err:?}").contains("try again in about 120 seconds"));

        // An absurd Retry-After is not a crash.
        let (url, _) = flaky(
            StatusCode::TOO_MANY_REQUESTS,
            10,
            &[("retry-after", "1e300")],
        )
        .await;
        let request = reqwest::Client::new().get(&url);
        let err = send_with("test", request, FAST).await.unwrap_err();
        assert!(format!("{err:?}").contains("too many requests"));
    }

    #[tokio::test]
    async fn other_answers_are_returned_as_they_are() {
        // A 400 or 404 would fail the same way again.
        let (url, hits) = flaky(StatusCode::BAD_REQUEST, 10, &[]).await;
        let request = reqwest::Client::new().get(&url);
        let (status, body) = send_with("test", request, FAST).await.unwrap();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "busy");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn requests_that_must_not_repeat_are_sent_once() {
        let (url, hits) = flaky(StatusCode::SERVICE_UNAVAILABLE, 10, &[]).await;
        let request = reqwest::Client::new().get(&url);
        let once = Retry {
            first_delay: Duration::from_millis(10),
            ..ONCE
        };
        let (status, _) = send_with("test", request, once).await.unwrap();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_refused_connection_is_tried_again_then_reported() {
        // Nothing listens on port 9 (discard) here.
        let request = reqwest::Client::new().get("http://127.0.0.1:9/");
        let started = Instant::now();
        let err = send_with("test", request, FAST).await.unwrap_err();
        assert!(format!("{err:?}").contains("could not reach the marketplace"));
        // Two waits: 10 ms and 20 ms.
        assert!(started.elapsed() >= Duration::from_millis(30));
    }

    #[tokio::test]
    async fn a_slow_answer_counts_as_a_timeout() {
        let app = Router::new().route(
            "/",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                "late"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let request = reqwest::Client::new().get(format!("http://{addr}/"));
        let err = send_with("test", request, FAST).await.unwrap_err();
        assert!(format!("{err:?}").contains("did not answer in time"));
    }
}

#[cfg(test)]
mod timing_tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn retry_after_takes_seconds_or_a_date() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(retry_after_value("30", now), Some(Duration::from_secs(30)));
        let later = httpdate::fmt_http_date(now + Duration::from_secs(90));
        assert_eq!(
            retry_after_value(&later, now),
            Some(Duration::from_secs(90))
        );
        // A date already past: no wait.
        let past = httpdate::fmt_http_date(now - Duration::from_secs(90));
        assert_eq!(retry_after_value(&past, now), Some(Duration::ZERO));
        assert_eq!(retry_after_value("soon", now), None);
        assert_eq!(retry_after_value("-5", now), None);
        let _ = SystemTime::now();
    }

    #[test]
    fn jitter_adds_at_most_a_quarter() {
        for _ in 0..50 {
            let waited = jitter(Duration::from_secs(4));
            assert!(waited >= Duration::from_secs(4) && waited <= Duration::from_secs(5));
        }
        assert_eq!(jitter(Duration::MAX), Duration::MAX);
    }

    #[tokio::test]
    async fn the_deadline_is_seen_inside_and_not_outside() {
        assert_eq!(time_left(), None);
        assert!(!out_of_time());
        let soon = Instant::now() + Duration::from_secs(1);
        with_deadline(soon, async {
            assert!(time_left().unwrap() <= Duration::from_secs(1));
            assert!(out_of_time());
        })
        .await;
    }
}

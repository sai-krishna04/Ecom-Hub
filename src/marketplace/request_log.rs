//! A raw record of every request we send to a marketplace and what came
//! back, in the table `marketplace_request_log`: one row per attempt, so a
//! retried call shows each try.
//!
//! Secrets are masked before anything is written: tokens, client secrets,
//! authorization headers and OAuth codes become "[redacted]", wherever they
//! appear (headers, query, form or JSON body). Order data itself (names,
//! addresses) is kept as the marketplace sent it; that is what the log is
//! for, and `MARKETPLACE_LOG_DAYS` limits how long it stays.
//!
//! Rows are grouped: every call made while answering one OMS request (all
//! pages of one date range, the token refresh before them...) shares a
//! `group_id`, with the user and the operation it was for.
//!
//! Writing a row never fails or noticeably slows the marketplace call: an
//! error is only logged, and a slow database is given up on after 2 s.

use std::{future::Future, sync::OnceLock, time::Duration};

use reqwest::header::HeaderMap;
use serde_json::{Map, Value};
use sqlx::PgPool;
use tokio::{sync::watch, task::JoinHandle};

/// Bodies longer than this are cut (with a note saying so).
const MAX_BODY: usize = 1024 * 1024;
const REDACTED: &str = "[redacted]";

static STORE: OnceLock<PgPool> = OnceLock::new();

/// Start writing rows to this database. Called once at startup (and by the
/// CLI commands that call marketplaces); until then nothing is written.
pub fn enable(pool: PgPool) {
    let _ = STORE.set(pool);
}

/// Delete rows older than `days`, now and then every hour, until `shutdown_rx`
/// signals shutdown (or its sender is dropped).
pub fn clean_up_every_hour(
    pool: PgPool,
    days: u32,
    shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(run_cleanup_loop(
        Duration::from_secs(3600),
        shutdown_rx,
        move || {
            let pool = pool.clone();
            async move {
                let deleted = sqlx::query(
                    "DELETE FROM marketplace_request_log
                      WHERE created_at < now() - make_interval(days => $1)",
                )
                .bind(days as i32)
                .execute(&pool)
                .await;
                match deleted {
                    Ok(done) if done.rows_affected() > 0 => tracing::info!(
                        "marketplace request log: removed {} row(s) older than {days} days",
                        done.rows_affected()
                    ),
                    Ok(_) => {}
                    Err(err) => {
                        tracing::warn!("marketplace request log: clean-up failed: {err}")
                    }
                }
            }
        },
    ))
}

async fn wait_for_shutdown(shutdown_rx: &mut watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
}

async fn run_cleanup_loop<F, Fut>(
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
    mut run_once: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            _ = run_once() => {}
        }
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

/// Who and what the calls inside `scope` are for.
#[derive(Clone)]
struct Context {
    user_id: String,
    operation: &'static str,
    group_id: String,
}

tokio::task_local! {
    static CONTEXT: Context;
}

/// Run `work` with every marketplace call inside it logged under one new
/// group, for this user and operation.
pub async fn scope<F: Future>(user_id: &str, operation: &'static str, work: F) -> F::Output {
    let context = Context {
        user_id: user_id.to_string(),
        operation,
        group_id: new_group_id(),
    };
    CONTEXT.scope(context, work).await
}

fn new_group_id() -> String {
    let mut bytes = [0u8; 8];
    // Only an identifier for grouping rows; if randomness fails, the time does.
    if getrandom::fill(&mut bytes).is_err() {
        bytes = chrono::Utc::now()
            .timestamp_nanos_opt()
            .unwrap_or_default()
            .to_be_bytes();
    }
    hex::encode(bytes)
}

/// The request half of a row, masked, taken once and reused for each attempt.
#[derive(Clone)]
pub struct Sent {
    pub method: String,
    pub url: String,
    pub headers: Value,
    pub body: Option<String>,
}

impl Sent {
    pub fn of(request: &reqwest::Request) -> Self {
        let form = request
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("x-www-form-urlencoded"));
        let body = request
            .body()
            .and_then(|body| body.as_bytes())
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .map(|text| {
                if form {
                    mask_form(&text)
                } else {
                    mask_text(&text)
                }
            });
        Self {
            method: request.method().to_string(),
            url: mask_url(request.url()),
            headers: mask_headers(request.headers()),
            body: body.map(cut),
        }
    }
}

/// What came back for one attempt: an answer, or an error before one.
pub enum Outcome<'a> {
    Answer {
        status: u16,
        headers: &'a HeaderMap,
        body: &'a str,
    },
    Failed(String),
}

/// Write one attempt's row.
pub async fn record(
    marketplace: &str,
    sent: &Sent,
    attempt: u32,
    duration: Duration,
    outcome: Outcome<'_>,
) {
    let Some(pool) = STORE.get() else { return };
    let context = CONTEXT.try_with(Context::clone).ok();
    let (status, headers, body, error) = match outcome {
        Outcome::Answer {
            status,
            headers,
            body,
        } => (
            Some(i32::from(status)),
            Some(mask_headers(headers).to_string()),
            Some(cut(mask_text(body))),
            None,
        ),
        Outcome::Failed(error) => (None, None, None, Some(error)),
    };
    let insert = sqlx::query(
        "INSERT INTO marketplace_request_log
            (marketplace, user_id, operation, group_id, attempt,
             method, url, request_headers, request_body,
             status, response_headers, response_body, error, duration_ms)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8::jsonb, $9,
                 $10, $11::jsonb, $12, $13, $14)",
    )
    .bind(marketplace)
    .bind(context.as_ref().map(|c| c.user_id.clone()))
    .bind(context.as_ref().map(|c| c.operation))
    .bind(context.as_ref().map(|c| c.group_id.clone()))
    .bind(attempt as i32)
    .bind(&sent.method)
    .bind(&sent.url)
    .bind(sent.headers.to_string())
    .bind(&sent.body)
    .bind(status)
    .bind(headers)
    .bind(body)
    .bind(error)
    .bind(i32::try_from(duration.as_millis()).unwrap_or(i32::MAX))
    .execute(pool);
    match tokio::time::timeout(Duration::from_secs(2), insert).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => tracing::warn!("marketplace request log: could not write a row: {err}"),
        Err(_) => tracing::warn!("marketplace request log: the database was too slow; row skipped"),
    }
}

/// Whether a header, query parameter, form field or JSON key holds a secret.
/// `form` adds the names that are only secret in a query or form (an OAuth
/// `code`), not in a JSON answer, where `code` is an error code.
fn secret(name: &str, form: bool) -> bool {
    let name = name.to_ascii_lowercase().replace('-', "_");
    let squashed = name.replace('_', "");
    [
        "secret",
        "password",
        "accesstoken",
        "refreshtoken",
        "idtoken",
        "securitytoken",
    ]
    .iter()
    .any(|part| squashed.contains(part))
        || matches!(
            name.as_str(),
            "authorization"
                | "proxy_authorization"
                | "cookie"
                | "set_cookie"
                | "api_key"
                | "apikey"
                | "x_api_key"
                | "signature"
                | "hmac"
        )
        || (form && name == "code")
}

fn mask_headers(headers: &HeaderMap) -> Value {
    let mut map = Map::new();
    for (name, value) in headers {
        let value = if secret(name.as_str(), true) {
            REDACTED.to_string()
        } else {
            String::from_utf8_lossy(value.as_bytes()).into_owned()
        };
        // A repeated header keeps its values together.
        match map.get_mut(name.as_str()) {
            Some(Value::String(first)) => {
                let first = std::mem::take(first);
                map.insert(name.to_string(), Value::from(vec![first, value]));
            }
            Some(Value::Array(values)) => values.push(Value::String(value)),
            _ => {
                map.insert(name.to_string(), Value::String(value));
            }
        }
    }
    Value::Object(map)
}

fn mask_url(url: &reqwest::Url) -> String {
    let mut url = url.clone();
    let _ = url.set_password(None);
    if url.query().is_some() {
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(name, value)| {
                let value = if secret(&name, true) {
                    REDACTED.to_string()
                } else {
                    value.into_owned()
                };
                (name.into_owned(), value)
            })
            .collect();
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.to_string()
}

fn mask_form(text: &str) -> String {
    let pairs = url::form_urlencoded::parse(text.as_bytes()).map(|(name, value)| {
        let value = if secret(&name, true) {
            REDACTED.into()
        } else {
            value
        };
        (name, value)
    });
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

/// A JSON body with its secret keys masked; any other text as it is.
fn mask_text(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut value) if value.is_object() || value.is_array() => {
            mask_json(&mut value);
            value.to_string()
        }
        _ => text.to_string(),
    }
}

fn mask_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map.iter_mut() {
                if secret(key, false) && !inner.is_null() {
                    *inner = Value::String(REDACTED.to_string());
                } else {
                    mask_json(inner);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(mask_json),
        _ => {}
    }
}

fn cut(mut text: String) -> String {
    if text.len() > MAX_BODY {
        let mut end = MAX_BODY;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let total = text.len();
        text.truncate(end);
        text.push_str(&format!("\n[cut: {total} bytes in all, first {end} kept]"));
    }
    text
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;
    use serde_json::json;

    use super::*;

    #[test]
    fn secrets_are_masked_everywhere() {
        let client = reqwest::Client::new();
        let request = client
            .post("https://api.example.com/token?grant_type=refresh&client_secret=s3&page=2")
            .header("Authorization", "Basic abc")
            .header("x-amz-access-token", "Atza|xyz")
            .header("X-Shopify-Access-Token", "shpat_1")
            .header("secret_key", "k")
            .header("x-partner-store", "MYNTRA")
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", "Atzr|abc"),
                ("client_id", "app-1"),
                ("client_secret", "cs"),
                ("code", "one-time"),
            ])
            .build()
            .unwrap();
        let sent = Sent::of(&request);
        let all = format!("{} {} {:?}", sent.url, sent.headers, sent.body);
        for secret in [
            "s3", "abc", "Atza|xyz", "shpat_1", "Atzr|abc", "cs", "one-time", "\"k\"",
        ] {
            assert!(!all.contains(secret), "{secret} leaked: {all}");
        }
        assert!(sent.url.contains("page=2") && sent.url.contains("grant_type=refresh"));
        assert_eq!(sent.headers["x-partner-store"], "MYNTRA");
        let body = sent.body.unwrap();
        assert!(body.contains("client_id=app-1") && body.contains("grant_type=refresh_token"));
        assert!(body.contains("code=%5Bredacted%5D"));
    }

    #[test]
    fn json_answers_keep_everything_but_tokens() {
        let answer = json!({
            "access_token": "shpat_x", "refresh_token": "shprt_y", "expires_in": 3600,
            "accessToken": "camel", "nextToken": "page-2",
            "errors": [{ "extensions": { "code": "THROTTLED" } }],
            "orders": [{ "name": "#1001", "shippingAddress": { "city": "Chennai" } }]
        });
        let masked: Value = serde_json::from_str(&mask_text(&answer.to_string())).unwrap();
        assert_eq!(masked["access_token"], REDACTED);
        assert_eq!(masked["refresh_token"], REDACTED);
        assert_eq!(masked["accessToken"], REDACTED);
        assert_eq!(masked["expires_in"], 3600);
        assert_eq!(masked["nextToken"], "page-2");
        assert_eq!(masked["errors"][0]["extensions"]["code"], "THROTTLED");
        assert_eq!(masked["orders"][0]["shippingAddress"]["city"], "Chennai");
        // Not JSON: kept as it is.
        assert_eq!(mask_text("<html>busy</html>"), "<html>busy</html>");
    }

    #[test]
    fn response_headers_mask_cookies_and_keep_repeats() {
        let mut headers = HeaderMap::new();
        headers.append("set-cookie", HeaderValue::from_static("session=1"));
        headers.append("x-request-id", HeaderValue::from_static("a"));
        headers.append("x-request-id", HeaderValue::from_static("b"));
        let masked = mask_headers(&headers);
        assert_eq!(masked["set-cookie"], REDACTED);
        assert_eq!(masked["x-request-id"], json!(["a", "b"]));
    }

    #[test]
    fn long_bodies_are_cut_on_a_character() {
        let text = "é".repeat(MAX_BODY);
        let cut = cut(text);
        assert!(cut.len() < MAX_BODY + 100);
        assert!(cut.contains("[cut: "));
    }

    #[tokio::test]
    async fn cleanup_loop_exits_promptly_on_shutdown_while_sleeping() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let runs = Arc::new(AtomicUsize::new(0));
        let (first_run_tx, first_run_rx) = tokio::sync::oneshot::channel();
        let first_run_tx = Arc::new(tokio::sync::Mutex::new(Some(first_run_tx)));

        let runs_clone = Arc::clone(&runs);
        let handle = tokio::spawn(run_cleanup_loop(
            Duration::from_secs(3600),
            shutdown_rx,
            move || {
                let runs = Arc::clone(&runs_clone);
                let first_run_tx = Arc::clone(&first_run_tx);
                async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                    if let Some(tx) = first_run_tx.lock().await.take() {
                        let _ = tx.send(());
                    }
                }
            },
        ));

        tokio::time::timeout(Duration::from_secs(1), first_run_rx)
            .await
            .expect("first cleanup run should complete")
            .expect("oneshot should not drop");
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("cleanup loop should wake and exit promptly on shutdown")
            .expect("cleanup task should not panic");
    }

    #[tokio::test]
    async fn clean_up_every_hour_cancels_cleanly_on_shutdown() {
        let pool = PgPool::connect_lazy("postgres://postgres@127.0.0.1:1/unused")
            .expect("lazy pool creation should succeed");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = clean_up_every_hour(pool, 30, shutdown_rx);

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("clean_up_every_hour should exit promptly on shutdown")
            .expect("clean_up_every_hour task should not panic");
    }
}

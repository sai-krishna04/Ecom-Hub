//! A raw record of every request we send to a marketplace and what came
//! back, in the table `marketplace_request_log`: one row per attempt, so a
//! retried call shows each try.
//!
//! Secrets are masked before anything is written: tokens, client secrets,
//! authorization headers and OAuth codes become "[redacted]", wherever they
//! appear (headers, a redirect's Location, query, form, JSON or plain-text
//! body). Buyers' personal data (names, contact details, addresses, tax IDs)
//! is removed too: the log is for finding faults, and Amazon's data
//! protection policy does not allow keeping it in plain text for that.
//! `MARKETPLACE_LOG_DAYS` limits how long rows stay.
//!
//! Rows are grouped: every call made while answering one OMS request (all
//! pages of one date range, the token refresh before them...) shares a
//! `group_id`, with the organization, user, seller and operation it was for.
//!
//! Writing a row never fails or slows the marketplace call: rows go to a
//! bounded queue that one background task writes in batches. If the queue is
//! full (the database is slow), rows are dropped and the drop is logged.

use std::{
    future::Future,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use reqwest::header::HeaderMap;
use sea_orm::{ActiveValue::Set, DatabaseConnection, EntityTrait};
use serde_json::{Map, Value};
use sqlx::PgPool;
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

use crate::entities::marketplace_request_log as log_row;

/// Bodies longer than this are cut (with a note saying so).
const MAX_BODY: usize = 1024 * 1024;
const REDACTED: &str = "[redacted]";
/// Rows waiting to be written; beyond this they are dropped.
const QUEUE: usize = 2000;
/// Rows written in one statement.
const BATCH: usize = 100;

enum Message {
    Row(Box<log_row::ActiveModel>),
    /// Answered once every row queued before it is written.
    Flush(oneshot::Sender<()>),
}

static QUEUE_TX: OnceLock<mpsc::Sender<Message>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Start writing rows to this database. Called once at startup (and by the
/// CLI commands that call marketplaces); until then nothing is written.
pub fn enable(db: DatabaseConnection) {
    let (tx, mut rx) = mpsc::channel::<Message>(QUEUE);
    if QUEUE_TX.set(tx).is_err() {
        return;
    }
    tokio::spawn(async move {
        let mut rows = Vec::with_capacity(BATCH);
        let mut flushes = Vec::new();
        while let Some(first) = rx.recv().await {
            let mut next = Some(first);
            // Take whatever else is already waiting, up to one batch.
            while let Some(message) = next {
                match message {
                    Message::Row(row) => rows.push(*row),
                    Message::Flush(done) => flushes.push(done),
                }
                next = if rows.len() < BATCH {
                    rx.try_recv().ok()
                } else {
                    None
                };
            }
            if !rows.is_empty() {
                let count = rows.len();
                let insert = log_row::Entity::insert_many(std::mem::take(&mut rows)).exec(&db);
                match tokio::time::timeout(Duration::from_secs(10), insert).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(
                            "marketplace request log: could not write {count} row(s): {err}"
                        );
                    }
                    Err(_) => tracing::warn!(
                        "marketplace request log: the database was too slow; {count} row(s) skipped"
                    ),
                }
            }
            for done in flushes.drain(..) {
                let _ = done.send(());
            }
        }
    });
}

/// Wait until every row queued so far is written (before a command exits,
/// or the server stops).
pub async fn flush() {
    let Some(tx) = QUEUE_TX.get() else { return };
    let (done, written) = oneshot::channel();
    if tx.send(Message::Flush(done)).await.is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(15), written).await;
    }
}

/// Rows deleted per statement, so retention never holds a long lock.
const DELETE_BATCH: i64 = 5000;

/// Delete rows older than `days`, now and then every hour, in small batches.
/// Only one server process does it at a time (an advisory lock); the others
/// skip that round.
///
/// Stops when `shutdown_rx` turns true (or its sender is dropped). A clean-up
/// already running is let finish: cut off mid-way, its connection would go
/// back to the pool still holding the advisory lock.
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
                match clean_up(&pool, days).await {
                    Ok(0) => {}
                    Ok(deleted) => tracing::info!(
                        "marketplace request log: removed {deleted} row(s) older than {days} days"
                    ),
                    Err(err) => tracing::warn!("marketplace request log: clean-up failed: {err}"),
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

/// Run `run_once`, then wait `interval` (or until shutdown), and again.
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
        run_once().await;
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown_rx) => break,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

async fn clean_up(pool: &PgPool, days: u32) -> Result<u64, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_lock(hashtext('marketplace_request_log retention'))",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !locked {
        return Ok(0);
    }
    let mut deleted = 0;
    let result = async {
        loop {
            let done = sqlx::query(
                "DELETE FROM marketplace_request_log
                  WHERE id IN (SELECT id FROM marketplace_request_log
                                WHERE created_at < now() - make_interval(days => $1)
                                LIMIT $2)",
            )
            // At most 3650 (checked in config), so this always fits.
            .bind(i32::try_from(days).unwrap_or(i32::MAX))
            .bind(DELETE_BATCH)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            deleted += done;
            if done < DELETE_BATCH as u64 {
                return Ok::<_, sqlx::Error>(deleted);
            }
            // Let other work in between batches.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    .await;
    let _ = sqlx::query("SELECT pg_advisory_unlock(hashtext('marketplace_request_log retention'))")
        .execute(&mut *conn)
        .await;
    result
}

/// Who and what the calls inside `scope` are for.
#[derive(Clone)]
struct Context {
    org_id: String,
    user_id: String,
    operation: &'static str,
    group_id: String,
    /// Known once the seller account is chosen (see `set_seller`).
    seller_id: Arc<Mutex<Option<String>>>,
}

tokio::task_local! {
    static CONTEXT: Context;
}

/// Run `work` with every marketplace call inside it logged under one new
/// group, for this organization, user and operation.
pub async fn scope<F: Future>(
    tenant: &super::Tenant,
    operation: &'static str,
    work: F,
) -> F::Output {
    let context = Context {
        org_id: tenant.org_id.clone(),
        user_id: tenant.user_id.clone(),
        operation,
        group_id: new_group_id(),
        seller_id: Arc::new(Mutex::new(tenant.seller.clone())),
    };
    CONTEXT.scope(context, work).await
}

/// Record which seller account the calls in this scope are for.
pub fn set_seller(seller_id: &str) {
    let _ = CONTEXT.try_with(|context| {
        *context
            .seller_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(seller_id.to_string());
    });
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
            .is_some_and(|value| {
                value
                    .to_ascii_lowercase()
                    .contains("application/x-www-form-urlencoded")
            });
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

/// Queue one attempt's row.
pub async fn record(
    marketplace: &str,
    sent: &Sent,
    attempt: u32,
    duration: Duration,
    outcome: Outcome<'_>,
) {
    let Some(queue) = QUEUE_TX.get() else { return };
    let context = CONTEXT.try_with(Context::clone).ok();
    let (status, headers, body, error) = match outcome {
        Outcome::Answer {
            status,
            headers,
            body,
        } => (
            Some(i32::from(status)),
            Some(mask_headers(headers)),
            Some(cut(mask_text(body))),
            None,
        ),
        Outcome::Failed(error) => (None, None, None, Some(error)),
    };
    let seller_id = context.as_ref().and_then(|c| {
        c.seller_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    });
    let row = log_row::ActiveModel {
        marketplace: Set(marketplace.to_string()),
        org_id: Set(context.as_ref().map(|c| c.org_id.clone())),
        user_id: Set(context.as_ref().map(|c| c.user_id.clone())),
        seller_id: Set(seller_id),
        operation: Set(context.as_ref().map(|c| c.operation.to_string())),
        group_id: Set(context.as_ref().map(|c| c.group_id.clone())),
        attempt: Set(i32::try_from(attempt).unwrap_or(i32::MAX)),
        method: Set(sent.method.clone()),
        url: Set(sent.url.clone()),
        request_headers: Set(sent.headers.clone()),
        request_body: Set(sent.body.clone()),
        status: Set(status),
        response_headers: Set(headers),
        response_body: Set(body),
        error: Set(error),
        duration_ms: Set(i32::try_from(duration.as_millis()).unwrap_or(i32::MAX)),
        ..Default::default()
    };
    if queue.try_send(Message::Row(Box::new(row))).is_err() {
        let dropped = DROPPED.fetch_add(1, Ordering::Relaxed) + 1;
        if dropped == 1 || dropped.is_power_of_two() {
            tracing::warn!("marketplace request log: queue full; {dropped} row(s) dropped so far");
        }
    }
}

/// What a buyer's personal data is replaced with in the log.
const PERSONAL: &str = "[personal data removed]";

/// Whether a JSON key holds a buyer's personal data: name, contact details,
/// addresses, tax ID. The log is for finding faults, and Amazon's data
/// protection policy (like the other marketplaces') does not allow keeping
/// buyers' details in plain text for that, so they never enter it. Whole
/// objects go (shippingAddress, buyer, recipient, customer...), so the names
/// inside them do too; an order's own `name` (#1001) is kept.
fn personal(name: &str) -> bool {
    let squashed = name.to_ascii_lowercase().replace(['_', '-'], "");
    [
        "email",
        "phone",
        "mobile",
        "contactnumber",
        "firstname",
        "lastname",
        "fullname",
        "buyername",
        "displayname",
        "address",
        "buyer",
        "recipient",
        "customer",
        "landmark",
        "gstin",
        "taxid",
    ]
    .iter()
    .any(|part| squashed.contains(part))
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
        let text = String::from_utf8_lossy(value.as_bytes()).into_owned();
        let value = if secret(name.as_str(), true) {
            REDACTED.to_string()
        } else if matches!(name.as_str(), "location" | "content-location" | "link") {
            // A redirect's address can carry a token or code in its query.
            match reqwest::Url::parse(&text) {
                Ok(url) => mask_url(&url),
                Err(_) => mask_tokens(&text),
            }
        } else {
            text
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

/// A JSON body with its secret and personal keys masked; a form-encoded
/// body (some token endpoints answer errors that way) with its secret fields
/// masked; any other text with token-like words masked.
fn mask_text(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut value) if value.is_object() || value.is_array() => {
            mask_json(&mut value);
            value.to_string()
        }
        _ if looks_like_form(text) => mask_form(text),
        _ => mask_tokens(text),
    }
}

/// `a=1&b=2` with at least one secret field name.
fn looks_like_form(text: &str) -> bool {
    !text.contains(char::is_whitespace)
        && text.contains('=')
        && url::form_urlencoded::parse(text.as_bytes()).any(|(name, _)| secret(&name, true))
}

/// Known token shapes found in plain text: Amazon (Atza|, Atzr|), Shopify
/// (shpat_, shpca_, shprt_, shpss_), and `access_token=`-style pairs.
fn mask_tokens(text: &str) -> String {
    const PREFIXES: [&str; 6] = ["Atza|", "Atzr|", "shpat_", "shpca_", "shprt_", "shpss_"];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let next = PREFIXES
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|at| (at, prefix.len())))
            .min_by_key(|(at, _)| *at);
        let Some((at, prefix_len)) = next else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..at]);
        out.push_str(REDACTED);
        let after = &rest[at + prefix_len..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '&' | ',' | '<' | ')'))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    for name in ["access_token=", "refresh_token=", "client_secret=", "code="] {
        let mut masked = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(at) = rest.find(name) {
            masked.push_str(&rest[..at + name.len()]);
            masked.push_str(REDACTED);
            let after = &rest[at + name.len()..];
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | '<'))
                .unwrap_or(after.len());
            rest = &after[end..];
        }
        masked.push_str(rest);
        out = masked;
    }
    out
}

fn mask_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map.iter_mut() {
                if secret(key, false) && !inner.is_null() {
                    *inner = Value::String(REDACTED.to_string());
                } else if personal(key) && !inner.is_null() {
                    *inner = Value::String(PERSONAL.to_string());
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
    fn tokens_in_plain_text_forms_and_redirects_are_masked() {
        let html = "<p>bad token Atza|IwEBIabc123 for shop</p>";
        assert_eq!(mask_text(html), "<p>bad token [redacted] for shop</p>");
        let form = "error=invalid&access_token=shpat_123&expires_in=3";
        let masked = mask_text(form);
        assert!(!masked.contains("shpat_123"), "{masked}");
        assert!(masked.contains("expires_in=3"));
        assert_eq!(
            mask_tokens("x refresh_token=abc&y=1"),
            "x refresh_token=[redacted]&y=1"
        );

        let mut headers = HeaderMap::new();
        headers.insert(
            "location",
            HeaderValue::from_static("https://x.example/cb?code=secret-code&shop=a"),
        );
        let masked = mask_headers(&headers).to_string();
        assert!(!masked.contains("secret-code"), "{masked}");
        assert!(masked.contains("shop=a"));
    }

    #[test]
    fn a_form_body_is_found_whatever_the_case_of_its_content_type() {
        let request = reqwest::Client::new()
            .post("https://x.example/token")
            .header("Content-Type", "Application/X-WWW-Form-Urlencoded")
            .body("client_secret=s3cret&grant_type=refresh_token")
            .build()
            .unwrap();
        let sent = Sent::of(&request);
        assert!(!sent.body.unwrap().contains("s3cret"));
    }

    #[test]
    fn buyers_personal_data_never_enters_the_log() {
        let answer = serde_json::json!({
            "orders": [{
                "name": "#1001",
                "email": "a@b.c",
                "phone": "+91 98765 43210",
                "shippingAddress": { "name": "Ravi", "address1": "1 Main St", "zip": "600001" },
                "buyer": { "buyerName": "Ravi", "buyerEmail": "x@y.z" },
                "customer": { "displayName": "Ravi" },
                "lineItems": [{ "name": "T-Shirt", "sku": "TS-1" }],
                "totalPriceSet": { "shopMoney": { "amount": "100.00" } }
            }],
            "shipments": [{ "deliveryAddress": { "firstName": "R" }, "buyerDetails": { "lastName": "K" } }]
        });
        let logged = mask_text(&answer.to_string());
        for private in [
            "a@b.c",
            "98765",
            "Ravi",
            "1 Main St",
            "600001",
            "x@y.z",
            "\"R\"",
            "\"K\"",
        ] {
            assert!(
                !logged.contains(private),
                "{private} reached the log: {logged}"
            );
        }
        // What is needed to find faults stays.
        for kept in ["#1001", "T-Shirt", "TS-1", "100.00"] {
            assert!(logged.contains(kept), "{kept} was removed: {logged}");
        }
    }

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
    fn json_answers_keep_everything_but_tokens_and_buyers_details() {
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
        // The buyer's address is personal data: removed as a whole.
        assert_eq!(masked["orders"][0]["shippingAddress"], PERSONAL);
        assert_eq!(masked["orders"][0]["name"], "#1001");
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
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        let handle = tokio::spawn(run_cleanup_loop(
            Duration::from_secs(3600),
            shutdown_rx,
            move || {
                let runs = Arc::clone(&counted);
                async move {
                    runs.fetch_add(1, Ordering::SeqCst);
                }
            },
        ));
        // The first run happens straight away; then the loop sleeps.
        tokio::time::timeout(Duration::from_secs(1), async {
            while runs.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the first clean-up should run at once");

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("the loop should wake and stop on shutdown")
            .expect("the clean-up task should not panic");
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn clean_up_every_hour_does_not_start_after_shutdown() {
        let pool = PgPool::connect_lazy("postgres://postgres@127.0.0.1:1/unused")
            .expect("a lazy pool needs no server");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        shutdown_tx.send(true).unwrap();
        let handle = clean_up_every_hour(pool, 30, shutdown_rx);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("clean_up_every_hour should stop at once")
            .expect("the clean-up task should not panic");
    }
}

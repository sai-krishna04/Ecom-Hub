//! Amazon orders, through the Selling Partner API (SP-API),
//! Orders API v2026-01-01.
//!
//! ```text
//! Access token (valid one hour), from the seller's refresh token:
//!   POST https://api.amazon.com/auth/o2/token
//!        grant_type=refresh_token, refresh_token, client_id, client_secret
//!   sent on every call as the header  x-amz-access-token
//!
//! Host, chosen by amazon_cred.region:
//!   na  https://sellingpartnerapi-na.amazon.com
//!   eu  https://sellingpartnerapi-eu.amazon.com   (includes Amazon India)
//!   fe  https://sellingpartnerapi-fe.amazon.com
//!
//! With AMAZON_SANDBOX=true the hosts are Amazon's sandbox instead (see `sandbox`).
//!
//! By date range:  GET /orders/2026-01-01/orders            (searchOrders)
//!   -> { "orders": [ Order, ... ], "pagination": { "nextToken": "..." } }
//! By order ID:    GET /orders/2026-01-01/orders/{orderId}  (getOrder)
//!   -> { "order": Order }
//! Errors:         { "errors": [ { "code": "...", "message": "..." } ] }
//! ```

pub mod convert;
mod sandbox;

use chrono::{Duration, NaiveDate, Utc};
use reqwest::StatusCode;
use serde_json::Value;
use sqlx::Row;

use super::{
    OrderList, OrderLookup, Source, day_end, day_start, not_connected, send, upstream, utc_text,
};
use crate::{crypto, error::ApiError, state::AppState};

const NAME: &str = "amazon";

/// Amazon allows a burst of 20 searchOrders calls, then one every three
/// minutes, so one request never fetches more than 20 pages (2000 orders).
const MAX_PAGES: usize = 20;

/// Extra parts of an order to ask for, most first: every part Amazon offers.
/// BUYER gives the buyer's name and (masked) e-mail, RECIPIENT the delivery
/// address, TAX the buyer's tax registration, PAYMENT payment and financing
/// details; PACKAGES the parcels, PROCEEDS / EXPENSE / PROMOTION the money,
/// CANCELLATION why an order was cancelled.
///
/// Amazon treats buyer, recipient, tax and payment as personal data and may
/// refuse them to an app without the restricted role. Each refusal (400 or
/// 403) moves one step down and asks again; a refusal of the last step is a
/// real error.
const INCLUDED_DATA_STEPS: [&str; 3] = [
    "BUYER,RECIPIENT,TAX,PAYMENT,FULFILLMENT,PROCEEDS,EXPENSE,PROMOTION,CANCELLATION,PACKAGES",
    "RECIPIENT,FULFILLMENT,PROCEEDS,EXPENSE,PROMOTION,CANCELLATION,PACKAGES",
    "FULFILLMENT,PROCEEDS,EXPENSE,PROMOTION,CANCELLATION,PACKAGES",
];
const INCLUDED_DATA: &str = INCLUDED_DATA_STEPS[0];

/// What to ask for after Amazon answered `status` to a request that asked
/// for `included_data`; `None` if this is not worth another try.
fn after_refusal(status: StatusCode, body: &Value, included_data: &str) -> Option<&'static str> {
    // A 403 is a refused role; a 400 counts only when it is about the data
    // asked for (a bad date or ID is a 400 too, and asking again with less
    // data would only spend Amazon's tight rate limit).
    let about_data = body.to_string().to_lowercase().contains("includeddata");
    let refused = status == StatusCode::FORBIDDEN || (status == StatusCode::BAD_REQUEST && about_data);
    if !refused {
        return None;
    }
    let step = INCLUDED_DATA_STEPS
        .iter()
        .position(|step| *step == included_data)?;
    let next = INCLUDED_DATA_STEPS.get(step + 1).copied()?;
    tracing::warn!(
        "{NAME}: {} refused (the app may lack the restricted role); asking for {next}",
        included_data
    );
    Some(next)
}

/// Amazon requires every request to identify the calling application.
const USER_AGENT: &str = "marketplace-middleware/0.1 (Language=Rust)";

// ---------------------------------------------------------------------------
// The two fetches
// ---------------------------------------------------------------------------

pub async fn orders_by_date_range(
    state: &AppState,
    user_id: &str,
    from_date: NaiveDate,
    to_date: NaiveDate,
) -> Result<OrderList, ApiError> {
    let Some(account) = load_account(state, user_id).await? else {
        return Err(not_connected(NAME));
    };

    let sandbox = state.config.amazon_sandbox;
    let now = Utc::now();
    let mut list = OrderList {
        orders: Vec::new(),
        source: source(state),
        complete: true,
    };
    // Amazon accepts times only up to two minutes ago, so "now" for a
    // range is three minutes back. A range starting later (in the future,
    // or the first minutes of today) has no orders yet.
    let latest = now - Duration::minutes(3);
    if !sandbox && day_start(from_date) > latest {
        return Ok(list);
    }

    let mut query = vec![
        ("marketplaceIds", account.marketplace_ids.join(",")),
        ("createdAfter", utc_text(day_start(from_date))),
        ("maxResultsPerPage", "100".to_string()),
        ("includedData", INCLUDED_DATA.to_string()),
    ];
    // Always bounded, so orders placed after the range (e.g. just after
    // midnight, when asking for yesterday) never slip in: the range's end,
    // or three minutes ago if that is earlier.
    let end = day_end(to_date).with_timezone(&Utc).min(latest);
    query.push(("createdBefore", utc_text(end.fixed_offset())));
    // The sandbox ignores real dates; it only answers its fixed test request.
    if sandbox {
        query = sandbox::search_query(&account.region);
    }

    let mut account = account;
    let mut token = access_token(state, &account).await?;
    let mut renewed = false;
    let url = format!(
        "{}/orders/2026-01-01/orders",
        api_host(state, &account.region)
    );
    let mut next_token: Option<String> = None;

    for _ in 0..MAX_PAGES {
        let mut request = state
            .http_client
            .get(&url)
            .header("x-amz-access-token", &token)
            .header("user-agent", USER_AGENT)
            .query(&query);
        if let Some(next) = &next_token {
            request = request.query(&[("paginationToken", next)]);
        }

        let (status, body) = send(NAME, request).await?;
        // A stored token Amazon no longer accepts: get a new one, once,
        // before reading the refusal as anything else.
        if let Some(fresh) = renew_if_refused(state, &mut account, status, &mut renewed).await? {
            token = fresh;
            continue;
        }
        let included = query
            .iter()
            .find(|(name, _)| *name == "includedData")
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        // Only the first page can be refused for this; the sandbox is fixed.
        if !sandbox
            && next_token.is_none()
            && let Some(next) = after_refusal(status, &body, &included)
        {
            for (name, value) in query.iter_mut() {
                if *name == "includedData" {
                    *value = next.to_string();
                }
            }
            continue;
        }
        if status != StatusCode::OK {
            return Err(api_error(status, &body));
        }
        if let Some(orders) = body["orders"].as_array() {
            list.orders.extend(orders.iter().cloned());
        }

        // `pagination` is absent on the last page. The sandbox's mock order
        // comes with a next-page token that leads nowhere, so stop after one.
        next_token = body["pagination"]["nextToken"].as_str().map(str::to_string);
        if next_token.is_none() || sandbox {
            return Ok(list);
        }
    }

    list.complete = false;
    Ok(list)
}

pub async fn order_by_id(
    state: &AppState,
    user_id: &str,
    order_id: &str,
) -> Result<OrderLookup, ApiError> {
    let Some(account) = load_account(state, user_id).await? else {
        return Err(not_connected(NAME));
    };

    // The sandbox only answers when asked for exactly the parts it expects.
    let included_data = if state.config.amazon_sandbox {
        sandbox::included_data_for(order_id)
    } else {
        INCLUDED_DATA
    };

    let mut account = account;
    let mut token = access_token(state, &account).await?;
    let mut url = reqwest::Url::parse(&api_host(state, &account.region))
        .map_err(|_| upstream(NAME, "the API address is not a valid URL"))?;
    // `push` escapes the order ID, so it cannot change the path.
    url.path_segments_mut()
        .map_err(|_| upstream(NAME, "the API address is not a valid URL"))?
        .extend(["orders", "2026-01-01", "orders", order_id]);

    let get = |included_data: &str, token: &str| {
        state
            .http_client
            .get(url.clone())
            .header("x-amz-access-token", token)
            .header("user-agent", USER_AGENT)
            .query(&[("includedData", included_data)])
    };

    let mut asked = included_data;
    let (mut status, mut body) = send(NAME, get(asked, &token)).await?;
    let mut renewed = false;
    if let Some(fresh) = renew_if_refused(state, &mut account, status, &mut renewed).await? {
        token = fresh;
        (status, body) = send(NAME, get(asked, &token)).await?;
    }
    while !state.config.amazon_sandbox
        && let Some(next) = after_refusal(status, &body, asked)
    {
        asked = next;
        (status, body) = send(NAME, get(asked, &token)).await?;
    }
    match status {
        StatusCode::OK => Ok(OrderLookup {
            order: body.get("order").filter(|order| !order.is_null()).cloned(),
            source: source(state),
        }),
        StatusCode::NOT_FOUND => Ok(OrderLookup {
            order: None,
            source: source(state),
        }),
        // The sandbox answers an order ID it does not know with a 400.
        StatusCode::BAD_REQUEST if state.config.amazon_sandbox => {
            Err(ApiError::BadRequest(format!(
                "The Amazon sandbox only knows these order IDs: {}",
                sandbox::known_order_ids().join(", ")
            )))
        }
        _ => Err(api_error(status, &body)),
    }
}

// ---------------------------------------------------------------------------
// Credentials and access token
// ---------------------------------------------------------------------------

/// One row of `amazon_cred`, with the secrets decrypted.
struct Account {
    id: String,
    region: String,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    marketplace_ids: Vec<String>,
    /// The stored access token, if it is still valid for a while.
    access_token: Option<String>,
}

/// The user's active Amazon account, or `None` if none is connected.
async fn load_account(state: &AppState, user_id: &str) -> Result<Option<Account>, ApiError> {
    let row = sqlx::query(
        "SELECT id, region, client_id, client_secret_enc, refresh_token_enc,
                amazon_marketplace_ids,
                -- Only hand back a token that will not expire mid-request.
                CASE WHEN access_token_expires_at > now() + interval '5 minutes'
                     THEN access_token_enc END AS access_token_enc
           FROM amazon_cred
          WHERE user_id = $1 AND is_active",
    )
    .bind(user_id)
    .fetch_optional(&state.db_pool)
    .await?;
    let Some(row) = row else { return Ok(None) };

    let key = &state.config.credential_key;
    let access_token = match row.try_get::<Option<Vec<u8>>, _>("access_token_enc")? {
        Some(stored) => Some(crypto::decrypt(key, &stored)?),
        None => None,
    };
    Ok(Some(Account {
        id: row.try_get("id")?,
        region: row.try_get("region")?,
        client_id: row.try_get("client_id")?,
        client_secret: crypto::decrypt(key, &row.try_get::<Vec<u8>, _>("client_secret_enc")?)?,
        refresh_token: crypto::decrypt(key, &row.try_get::<Vec<u8>, _>("refresh_token_enc")?)?,
        marketplace_ids: row.try_get("amazon_marketplace_ids")?,
        access_token,
    }))
}

/// The stored access token if it is still valid; otherwise a new one from
/// Amazon, which is then stored (encrypted) for the next requests.
async fn access_token(state: &AppState, account: &Account) -> Result<String, ApiError> {
    if let Some(token) = &account.access_token {
        return Ok(token.clone());
    }

    let request = state
        .http_client
        .post(&state.config.amazon_token_url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", account.refresh_token.as_str()),
            ("client_id", account.client_id.as_str()),
            ("client_secret", account.client_secret.as_str()),
        ]);
    let (status, body) = send(NAME, request).await?;
    let Some(token) = body["access_token"]
        .as_str()
        .filter(|_| status.is_success())
    else {
        let reason = body["error_description"]
            .as_str()
            .unwrap_or("no reason given");
        return Err(upstream(
            NAME,
            format!("could not get an access token ({status}): {reason}"),
        ));
    };

    let lifetime_seconds = body["expires_in"].as_f64().unwrap_or(3600.0);
    sqlx::query(
        "UPDATE amazon_cred
            SET access_token_enc = $2,
                access_token_expires_at = now() + make_interval(secs => $3)
          WHERE id = $1",
    )
    .bind(&account.id)
    .bind(crypto::encrypt(&state.config.credential_key, token)?)
    .bind(lifetime_seconds)
    .execute(&state.db_pool)
    .await?;

    Ok(token.to_string())
}

/// After a 401 or 403 on a stored (cached) token: forget that token and get
/// a new one, once per fetch. Amazon can revoke a token before its expiry;
/// without this every request would fail until the cached one ran out.
/// Returns the new token, or None if there is nothing to renew.
async fn renew_if_refused(
    state: &AppState,
    account: &mut Account,
    status: StatusCode,
    renewed: &mut bool,
) -> Result<Option<String>, ApiError> {
    let refused = matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
    if !refused || *renewed || account.access_token.is_none() || state.config.amazon_sandbox {
        return Ok(None);
    }
    *renewed = true;
    tracing::warn!("{NAME}: the stored access token was refused; getting a new one");
    sqlx::query(
        "UPDATE amazon_cred SET access_token_enc = NULL, access_token_expires_at = NULL
          WHERE id = $1",
    )
    .bind(&account.id)
    .execute(&state.db_pool)
    .await?;
    account.access_token = None;
    access_token(state, account).await.map(Some)
}

/// Real API or Amazon's sandbox, as chosen by `AMAZON_SANDBOX`.
fn source(state: &AppState) -> Source {
    if state.config.amazon_sandbox {
        Source::Sandbox
    } else {
        Source::Live
    }
}

fn api_host(state: &AppState, region: &str) -> String {
    if let Some(test_url) = &state.config.amazon_api_url {
        return test_url.clone();
    }
    if state.config.amazon_sandbox {
        return sandbox::host(region).to_string();
    }
    match region {
        "na" => "https://sellingpartnerapi-na.amazon.com",
        "fe" => "https://sellingpartnerapi-fe.amazon.com",
        _ => "https://sellingpartnerapi-eu.amazon.com",
    }
    .to_string()
}

/// Turn Amazon's `{"errors":[{"code","message"}]}` into our error.
fn api_error(status: StatusCode, body: &Value) -> ApiError {
    let error = &body["errors"][0];
    let code = error["code"].as_str().unwrap_or("error");
    let message = error["message"].as_str().unwrap_or("no message");
    // `details` is optional and often holds the actual reason.
    let details = error["details"]
        .as_str()
        .filter(|details| !details.is_empty() && *details != message);
    let reason = match details {
        Some(details) => format!("{message} {details}"),
        None => message.to_string(),
    };
    upstream(NAME, format!("{code}: {reason} (HTTP {})", status.as_u16()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_asks_for_less_step_by_step() {
        let [all, recipient, none] = INCLUDED_DATA_STEPS;
        let about_data = serde_json::json!({"errors": [{"message": "Invalid includedData value"}]});
        let other = serde_json::json!({"errors": [{"message": "createdAfter is invalid"}]});
        assert_eq!(after_refusal(StatusCode::FORBIDDEN, &other, all), Some(recipient));
        assert_eq!(after_refusal(StatusCode::BAD_REQUEST, &about_data, recipient), Some(none));
        // A 400 about something else (a date, an ID) is reported, not retried.
        assert_eq!(after_refusal(StatusCode::BAD_REQUEST, &other, all), None);
        // Nothing personal left to give up: the error is reported.
        assert_eq!(after_refusal(StatusCode::FORBIDDEN, &other, none), None);
        // Other failures are not about personal data.
        assert_eq!(after_refusal(StatusCode::UNAUTHORIZED, &other, all), None);
        assert_eq!(after_refusal(StatusCode::TOO_MANY_REQUESTS, &other, all), None);
        // A sandbox value (not one of the steps) is never changed.
        assert_eq!(
            after_refusal(StatusCode::BAD_REQUEST, &about_data, "RECIPIENT,PROCEEDS,FULFILLMENT"),
            None
        );
    }
}

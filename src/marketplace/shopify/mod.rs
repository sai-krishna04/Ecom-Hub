//! Shopify orders, through the GraphQL Admin API (version 2026-10).
//!
//! ```text
//! Access token, one of two ways (see `Auth`):
//!   1. A permanent token (shpat_...) from a legacy custom app. Used as it is.
//!   2. A client ID and client secret from a Dev Dashboard app:
//!        POST https://{shop}/admin/oauth/access_token
//!             grant_type=client_credentials, client_id, client_secret
//!      -> a token valid for 24 hours.
//!   sent on every call as the header  X-Shopify-Access-Token
//!
//! Every fetch:  POST https://{shop}/admin/api/2026-10/graphql.json
//!   { "query": "<GraphQL>", "variables": { ... } }
//!   -> { "data": { "orders": { "nodes": [ Order, ... ], "pageInfo": { ... } } } }
//!
//! By date range:  orders(query: "created_at:>='...' created_at:<='...'")
//! By order ID:    orders(query: "name:1001")     (the order number, e.g. #1001)
//! Errors:         { "errors": [ { "message": "...", "extensions": { "code": "..." } } ] }
//!
//! Note: by default Shopify only returns orders from the last 60 days; older
//! ones need the read_all_orders scope on the app.
//! ```

use chrono::NaiveDate;
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;

use super::{
    OrderList, OrderLookup, Source, day_end, day_start, not_connected, send, upstream, utc_text,
};
use crate::{crypto, error::ApiError, state::AppState};

const NAME: &str = "shopify";

/// Shopify supports each API version for at least 12 months; 2026-10 is
/// available until October 2027. Move to a newer version before then.
const API_VERSION: &str = "2026-10";

/// Upper limit of pages for one date-range request (100 orders per page).
const MAX_PAGES: usize = 20;

/// The GraphQL query for both fetches. Customer and address fields are left
/// out: Shopify treats them as protected customer data, which an app must be
/// approved for.
const ORDERS_QUERY: &str = "
query Orders($search: String!, $after: String) {
  orders(first: 100, after: $after, query: $search, sortKey: CREATED_AT) {
    nodes {
      id
      name
      createdAt
      updatedAt
      cancelledAt
      displayFinancialStatus
      displayFulfillmentStatus
      currencyCode
      totalPriceSet { shopMoney { amount currencyCode } }
      lineItems(first: 50) { nodes { id name sku quantity } }
    }
    pageInfo { hasNextPage endCursor }
  }
}";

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

    let search = format!(
        "created_at:>='{}' created_at:<='{}'",
        utc_text(day_start(from_date)),
        utc_text(day_end(to_date))
    );
    let token = access_token(state, &account).await?;
    let mut list = OrderList {
        orders: Vec::new(),
        source: Source::Live,
        complete: true,
    };
    let mut after: Option<String> = None;

    for _ in 0..MAX_PAGES {
        let data = graphql(state, &account, &token, &search, after.as_deref()).await?;
        let orders = &data["orders"];
        if let Some(nodes) = orders["nodes"].as_array() {
            list.orders.extend(nodes.iter().cloned());
        }

        // `endCursor` marks where the next page starts.
        after = orders["pageInfo"]["endCursor"].as_str().map(str::to_string);
        if orders["pageInfo"]["hasNextPage"].as_bool() != Some(true) || after.is_none() {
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
    // The ID is the order number shown in Shopify, with or without the "#".
    let number = order_id.trim_start_matches('#');
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if number.is_empty() || !number.chars().all(allowed) {
        return Err(ApiError::BadRequest(
            "a Shopify order ID is its order number, for example 1001".to_string(),
        ));
    }
    let name = format!("#{number}");

    let Some(account) = load_account(state, user_id).await? else {
        return Err(not_connected(NAME));
    };

    let token = access_token(state, &account).await?;
    let search = format!("name:{number}");
    let data = graphql(state, &account, &token, &search, None).await?;

    // The search can also match similar numbers, so pick the exact one.
    let order = data["orders"]["nodes"].as_array().and_then(|nodes| {
        nodes
            .iter()
            .find(|order| {
                let found = order["name"].as_str().unwrap_or_default();
                found == name || found == number
            })
            .cloned()
    });
    Ok(OrderLookup {
        order,
        source: Source::Live,
    })
}

/// Run `ORDERS_QUERY` and return its `data`.
async fn graphql(
    state: &AppState,
    account: &Account,
    token: &str,
    search: &str,
    after: Option<&str>,
) -> Result<Value, ApiError> {
    let url = format!(
        "{}/admin/api/{API_VERSION}/graphql.json",
        api_base(state, account)
    );
    let request = state
        .http_client
        .post(url)
        .header("X-Shopify-Access-Token", token)
        // Values travel as variables, never pasted into the query text.
        .json(&json!({
            "query": ORDERS_QUERY,
            "variables": { "search": search, "after": after },
        }));

    let (status, body) = send(NAME, request).await?;

    // Shopify reports many failures inside a 200 response.
    if let Some(error) = body["errors"].as_array().and_then(|errors| errors.first()) {
        let code = error["extensions"]["code"].as_str().unwrap_or("error");
        let message = error["message"].as_str().unwrap_or("no message");
        return Err(upstream(NAME, format!("{code}: {message}")));
    }
    if status != StatusCode::OK {
        // For example 401: the token is wrong or was revoked.
        let detail = body["errors"].as_str().unwrap_or("no message");
        return Err(upstream(
            NAME,
            format!("{detail} (HTTP {})", status.as_u16()),
        ));
    }
    Ok(body["data"].clone())
}

// ---------------------------------------------------------------------------
// Credentials and access token
// ---------------------------------------------------------------------------

/// How this store's access token is obtained.
enum Auth {
    /// A permanent token from a legacy custom app.
    PermanentToken(String),
    /// A Dev Dashboard app: trade the client ID and secret for a 24-hour token.
    ClientCredentials {
        client_id: String,
        client_secret: String,
        /// The stored access token, if it is still valid for a while.
        access_token: Option<String>,
    },
}

/// One row of `shopify_cred`, with the secrets decrypted.
struct Account {
    id: String,
    shop_domain: String,
    auth: Auth,
}

/// The user's active Shopify store, or `None` if none is connected.
async fn load_account(state: &AppState, user_id: &str) -> Result<Option<Account>, ApiError> {
    let row = sqlx::query(
        "SELECT id, shop_domain, client_id, client_secret_enc,
                -- A permanent token has no expiry. A 24-hour token is only
                -- handed back if it will not expire mid-request.
                CASE WHEN access_token_expires_at IS NULL
                       OR access_token_expires_at > now() + interval '5 minutes'
                     THEN access_token_enc END AS access_token_enc
           FROM shopify_cred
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
    let client_id: Option<String> = row.try_get("client_id")?;
    let client_secret: Option<Vec<u8>> = row.try_get("client_secret_enc")?;

    let auth = match (client_id, client_secret, access_token) {
        (Some(client_id), Some(client_secret), access_token) => Auth::ClientCredentials {
            client_id,
            client_secret: crypto::decrypt(key, &client_secret)?,
            access_token,
        },
        (_, _, Some(token)) => Auth::PermanentToken(token),
        // The table's constraints rule this out.
        _ => {
            return Err(upstream(
                NAME,
                "the stored credentials are incomplete; connect again",
            ));
        }
    };
    Ok(Some(Account {
        id: row.try_get("id")?,
        shop_domain: row.try_get("shop_domain")?,
        auth,
    }))
}

/// The access token to use: the permanent one, the stored 24-hour one if it
/// is still valid, or a new 24-hour one from Shopify (then stored, encrypted).
async fn access_token(state: &AppState, account: &Account) -> Result<String, ApiError> {
    let (client_id, client_secret) = match &account.auth {
        Auth::PermanentToken(token) => return Ok(token.clone()),
        Auth::ClientCredentials {
            access_token: Some(token),
            ..
        } => return Ok(token.clone()),
        Auth::ClientCredentials {
            client_id,
            client_secret,
            ..
        } => (client_id, client_secret),
    };

    let request = state
        .http_client
        .post(format!(
            "{}/admin/oauth/access_token",
            api_base(state, account)
        ))
        .form(&[
            ("grant_type", "client_credentials"),
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
        ]);
    let (status, body) = send(NAME, request).await?;
    let Some(token) = body["access_token"]
        .as_str()
        .filter(|_| status.is_success())
    else {
        let reason = body["error_description"]
            .as_str()
            .or_else(|| body["error"].as_str())
            .unwrap_or("no reason given");
        return Err(upstream(
            NAME,
            format!("could not get an access token ({status}): {reason}"),
        ));
    };

    let lifetime_seconds = body["expires_in"].as_f64().unwrap_or(86399.0);
    sqlx::query(
        "UPDATE shopify_cred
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

/// "https://my-store.myshopify.com", or the stand-in server during tests.
fn api_base(state: &AppState, account: &Account) -> String {
    match &state.config.shopify_api_url {
        Some(test_url) => test_url.clone(),
        None => format!("https://{}", account.shop_domain),
    }
}

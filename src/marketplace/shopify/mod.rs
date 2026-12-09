//! Shopify orders, through the GraphQL Admin API (version 2026-10).
//!
//! ```text
//! Access token, one of three ways (see `Auth`):
//!   1. OAuth: the seller authorized our Shopify app (see `oauth`). The token
//!      lasts one hour and is renewed with the store's refresh token.
//!   2. A permanent token (shpat_...) from a legacy custom app. Used as it is.
//!   3. A client ID and client secret from the seller's own Dev Dashboard app:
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
//! Orders are answered in the common OMS format (see `convert`).
//!
//! With SHOPIFY_MOCK=true all of this goes to a built-in stand-in instead of
//! Shopify (see `mock`).
//!
//! Note: by default Shopify only returns orders from the last 60 days; older
//! ones need the read_all_orders scope on the app.
//! ```

pub mod convert;
pub mod mock;
pub mod oauth;

use std::{
    sync::atomic::{AtomicU8, Ordering},
    time::Duration,
};

use chrono::{NaiveDate, Utc};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;

use super::{OrderList, OrderLookup, Source, day_end, day_start, ist, send, upstream, utc_text};
use crate::{config::AppConfig, crypto, error::ApiError, state::AppState};

const NAME: &str = "shopify";

/// Shopify supports each API version for at least 12 months; 2026-10 is
/// available until October 2027. Move to a newer version before then.
const API_VERSION: &str = "2026-10";

/// Upper limit of pages for one date-range request (10 orders per page).
const MAX_PAGES: usize = 50;

/// How often a call that Shopify throttled is tried again.
const THROTTLE_RETRIES: usize = 3;

/// How much protected customer data the orders query asks for. Shopify gives
/// it only to apps approved for it, and refuses the whole query otherwise.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Protected {
    /// The buyer's name (from the shipping, else billing address) and the
    /// shipping town, state, postcode and country.
    Everything = 2,
    /// The shipping town, state, postcode and country.
    Address = 1,
    Nothing = 0,
}

impl Protected {
    fn from_u8(level: u8) -> Self {
        match level {
            2 => Self::Everything,
            1 => Self::Address,
            _ => Self::Nothing,
        }
    }

    fn less(self) -> Option<Self> {
        match self {
            Self::Everything => Some(Self::Address),
            Self::Address => Some(Self::Nothing),
            Self::Nothing => None,
        }
    }
}

/// What the orders query asks for, for one store. The most protected data is
/// asked for first; each time Shopify refuses it, the query goes again with
/// less, and stays that way for the rest of this request.
struct OrdersQuery {
    scopes: Option<String>,
    protected: AtomicU8,
}

impl OrdersQuery {
    fn new(scopes: Option<&str>) -> Self {
        Self {
            scopes: scopes.map(str::to_string),
            protected: AtomicU8::new(Protected::Everything as u8),
        }
    }

    fn protected(&self) -> Protected {
        Protected::from_u8(self.protected.load(Ordering::Relaxed))
    }

    fn text(&self) -> String {
        orders_query(self.scopes.as_deref(), self.protected())
    }

    /// If Shopify refused protected customer data, ask for less from now on
    /// and return what is still asked for; `None` if there is nothing left to
    /// give up (the error is then a real one).
    fn step_down_if_refused(&self, errors: &[Value]) -> Option<Protected> {
        let refused = errors.iter().any(|error| {
            error["extensions"]["code"].as_str() == Some("ACCESS_DENIED")
                && (error["path"].to_string().contains("Address")
                    || error["message"].as_str().is_some_and(|m| {
                        m.contains("ddress") || m.contains("protected") || m.contains("approved")
                    }))
        });
        if !refused {
            return None;
        }
        let less = self.protected().less()?;
        self.protected.store(less as u8, Ordering::Relaxed);
        Some(less)
    }
}

/// The GraphQL query for both fetches, for a store that granted `scopes`.
/// Street, phone and email are never asked for.
///
/// Where an order ships from needs scopes beyond read_orders, and Shopify
/// refuses the whole query if it asks for a field the store did not grant:
/// - read_customers: the name on the buyer's account (`customer`);
/// - read_locations: each fulfillment's location (and its tracking);
/// - read_merchant_managed_fulfillment_orders: the location assigned to ship
///   what has not shipped yet.
///
/// With the scopes unknown (a permanent token) neither is asked for.
///
/// Shopify refuses any single query that could cost more than 1000 points,
/// estimated from the page sizes asked for. On a real store this query is
/// estimated at 46 points (with fulfillments), so there is ample room.
/// Whether a scope is granted. A `write_` scope includes its `read_` one
/// (Shopify lists only write_orders when both were asked for).
fn granted(scopes: Option<&str>, wanted: &str) -> bool {
    let write = wanted.strip_prefix("read_").map(|rest| format!("write_{rest}"));
    scopes.is_some_and(|scopes| {
        scopes
            .split(',')
            .map(str::trim)
            .any(|scope| scope == wanted || Some(scope) == write.as_deref())
    })
}

fn orders_query(scopes: Option<&str>, protected: Protected) -> String {
    let granted = |wanted: &str| granted(scopes, wanted);
    const ADDRESS: &str = "{ name firstName lastName company address1 address2 city \
                           province provinceCode zip country countryCodeV2 phone }";
    let mut extra = String::new();
    match protected {
        Protected::Everything => {
            extra.push_str("\n      email\n      phone");
            extra.push_str(&format!("\n      shippingAddress {ADDRESS}"));
            extra.push_str(&format!("\n      billingAddress {ADDRESS}"));
            // The account holder: a customer record, which needs its own scope.
            if granted("read_customers") {
                extra.push_str("\n      customer { id displayName email phone }");
            }
        }
        Protected::Address => extra
            .push_str("\n      shippingAddress { city province provinceCode zip countryCodeV2 }"),
        Protected::Nothing => {}
    }
    if granted("read_locations") {
        extra.push_str(
            "
      fulfillments(first: 5) {
        id
        name
        status
        displayStatus
        createdAt
        inTransitAt
        deliveredAt
        estimatedDeliveryAt
        trackingInfo(first: 3) { company number url }
        location { id name address { city province zip countryCode } }
        fulfillmentLineItems(first: 10) { nodes { quantity lineItem { id } } }
      }",
        );
    }
    if granted("read_merchant_managed_fulfillment_orders") {
        extra.push_str(
            "
      fulfillmentOrders(first: 3) {
        nodes {
          status
          assignedLocation { name city province zip countryCode location { id } }
        }
      }",
        );
    }
    // Product and variant records need read_products.
    let product = if granted("read_products") {
        "\n          product { id }\n          variant { id }"
    } else {
        ""
    };

    const MONEY: &str = "{ shopMoney { amount currencyCode } }";
    let query = "
query Orders($search: String!, $after: String) {
  orders(first: 10, after: $after, query: $search, sortKey: CREATED_AT) {
    nodes {
      id
      name
      createdAt
      processedAt
      updatedAt
      closedAt
      cancelledAt
      cancelReason
      test
      sourceName
      app { name }
      displayFinancialStatus
      displayFulfillmentStatus
      paymentGatewayNames
      currencyCode
      taxesIncluded
      note
      tags
      discountCodes
      customAttributes { key value }
      subtotalPriceSet MONEY
      totalDiscountsSet MONEY
      totalShippingPriceSet MONEY
      totalTaxSet MONEY
      totalPriceSet MONEY
      totalRefundedSet MONEY
      currentTotalPriceSet MONEY
      currentSubtotalPriceSet MONEY
      currentTotalDiscountsSet MONEY
      currentTotalTaxSet MONEY
      currentShippingPriceSet MONEY
      returnStatus
      taxLines { title rate priceSet MONEY }
      shippingLines(first: 5) {
        nodes { title code source carrierIdentifier originalPriceSet MONEY discountedPriceSet MONEY }
      }
      discountApplications(first: 10) {
        nodes {
          __typename
          allocationMethod
          targetType
          value {
            ... on MoneyV2 { amount currencyCode }
            ... on PricingPercentageValue { percentage }
          }
          ... on DiscountCodeApplication { code }
          ... on ManualDiscountApplication { title }
          ... on AutomaticDiscountApplication { title }
          ... on ScriptDiscountApplication { title }
        }
      }
      refunds(first: 10) { id createdAt note totalRefundedSet MONEY }
      transactions(first: 10) { id kind status gateway processedAt amountSet MONEY }
      lineItems(first: 25) {
        nodes {
          id
          name
          title
          variantTitle
          sku
          vendor
          quantity
          currentQuantity
          unfulfilledQuantity
          requiresShipping
          isGiftCard
          image { url }PRODUCT
          customAttributes { key value }
          originalUnitPriceSet MONEY
          discountedUnitPriceAfterAllDiscountsSet MONEY
          originalTotalSet MONEY
          totalDiscountSet MONEY
          taxLines { title rate priceSet MONEY }
        }
        pageInfo { hasNextPage }
      }EXTRA
    }
    pageInfo { hasNextPage endCursor }
  }
}";
    query
        .replace("MONEY", MONEY)
        .replace("PRODUCT", product)
        .replace("EXTRA", &extra)
}

// ---------------------------------------------------------------------------
// The two fetches
// ---------------------------------------------------------------------------

pub async fn orders_by_date_range(
    state: &AppState,
    user_id: &str,
    from_date: NaiveDate,
    to_date: NaiveDate,
) -> Result<OrderList, ApiError> {
    let Some(mut account) = load_account(state, user_id).await? else {
        return Err(not_connected());
    };
    // The scopes on record come with the stored token, so they can be older
    // than what the store now grants (a new app version added
    // read_all_orders). Before refusing, get a fresh token, which records
    // the current scopes, and check again. A permanent token's scopes are
    // not on record, so it is never refused here.
    if check_history_limit(&account, from_date).is_err()
        && !matches!(account.auth, Auth::PermanentToken(_))
    {
        // Ask Shopify which scopes the app has now. This reads them with the
        // current token: no token is renewed (a renewal would replace the
        // refresh token on every such request).
        tracing::info!("{NAME}: checking for newly granted scopes before refusing the range");
        let token = access_token(state, &account, false).await?;
        let base = api_base(&state.config, &account.shop_domain);
        if let Some(scopes) = current_scopes(&state.http_client, &base, &token).await {
            sqlx::query("UPDATE shopify_cred SET scopes = $2 WHERE id = $1 AND user_id = $3")
                .bind(&account.id)
                .bind(&scopes)
                .bind(user_id)
                .execute(&state.db_pool)
                .await?;
            account.scopes = Some(scopes);
        }
        check_history_limit(&account, from_date)?;
    }

    let mut token = access_token(state, &account, false).await?;
    let base = api_base(&state.config, &account.shop_domain);
    let search = date_search(from_date, to_date);
    let query = OrdersQuery::new(account.scopes.as_deref());
    let mut result = fetch_all(&state.http_client, &base, &token, &query, &search).await;
    if rejected(&result, &account) {
        token = renewed_token(state, &account).await?;
        result = fetch_all(&state.http_client, &base, &token, &query, &search).await;
    }
    match result {
        Ok((orders, complete)) => Ok(OrderList {
            orders,
            source: source(state),
            complete,
        }),
        Err(failure) => Err(api_error(state, &account, failure).await),
    }
}

pub async fn order_by_id(
    state: &AppState,
    user_id: &str,
    order_id: &str,
) -> Result<OrderLookup, ApiError> {
    // The ID is the order name shown in Shopify, with or without the "#".
    // Stores can give names any prefix or suffix ("ESD/1001", "1001.IN"), so
    // anything printable is accepted; it travels as a GraphQL variable.
    let number = order_id.trim().trim_start_matches('#');
    if number.is_empty() || number.len() > 100 || number.chars().any(char::is_control) {
        return Err(ApiError::BadRequest(
            "a Shopify order ID is its order name, for example 1001".to_string(),
        ));
    }

    let Some(account) = load_account(state, user_id).await? else {
        return Err(not_connected());
    };

    let mut token = access_token(state, &account, false).await?;
    let base = api_base(&state.config, &account.shop_domain);
    let query = OrdersQuery::new(account.scopes.as_deref());
    let mut result = fetch_one(&state.http_client, &base, &token, &query, number).await;
    if rejected(&result, &account) {
        token = renewed_token(state, &account).await?;
        result = fetch_one(&state.http_client, &base, &token, &query, number).await;
    }
    match result {
        Ok(order) => Ok(OrderLookup {
            order,
            source: source(state),
        }),
        Err(failure) => Err(api_error(state, &account, failure).await),
    }
}

/// Without the read_all_orders scope Shopify silently leaves out orders older
/// than 60 days, so the answer would look complete while it is not. Refuse
/// such a range instead, when the store's granted scopes are known.
fn check_history_limit(account: &Account, from_date: NaiveDate) -> Result<(), ApiError> {
    let Some(scopes) = &account.scopes else {
        return Ok(());
    };
    if scopes
        .split(',')
        .any(|scope| scope.trim() == "read_all_orders")
    {
        return Ok(());
    }
    // The first whole day (in India) that is inside the 60 days.
    let earliest = (Utc::now() - chrono::Duration::days(60))
        .with_timezone(&ist())
        .date_naive()
        + chrono::Duration::days(1);
    if from_date < earliest {
        return Err(ApiError::BadRequest(format!(
            "Shopify gives this app only the last 60 days of orders (the store has not \
             granted read_all_orders), so from_date must be {earliest} or later"
        )));
    }
    Ok(())
}

fn source(state: &AppState) -> Source {
    if state.config.shopify_mock {
        Source::Sandbox
    } else {
        Source::Live
    }
}

// ---------------------------------------------------------------------------
// The GraphQL calls. They need only an HTTP client and an address, so the
// tests can run them against the mock.
// ---------------------------------------------------------------------------

/// Why a GraphQL call failed.
#[derive(Debug)]
enum Failure {
    /// 401: the access token is wrong, expired or was revoked.
    Unauthorized,
    Api(ApiError),
}

fn date_search(from_date: NaiveDate, to_date: NaiveDate) -> String {
    format!(
        "created_at:>='{}' created_at:<='{}'",
        utc_text(day_start(from_date)),
        utc_text(day_end(to_date))
    )
}

/// Every order matching `search`, page by page. The flag is `false` if there
/// were more pages than `MAX_PAGES`.
async fn fetch_all(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    query: &OrdersQuery,
    search: &str,
) -> Result<(Vec<Value>, bool), Failure> {
    let mut found = Vec::new();
    let mut after: Option<String> = None;

    for _ in 0..MAX_PAGES {
        let data = graphql(http, base, token, query, search, after.as_deref()).await?;
        let orders = &data["orders"];
        if let Some(nodes) = orders["nodes"].as_array() {
            found.extend(nodes.iter().cloned());
        }

        // `endCursor` marks where the next page starts.
        after = orders["pageInfo"]["endCursor"].as_str().map(str::to_string);
        if orders["pageInfo"]["hasNextPage"].as_bool() != Some(true) || after.is_none() {
            return Ok((found, true));
        }
    }
    Ok((found, false))
}

/// The scopes the app holds on the store now, comma-separated, or None if
/// Shopify did not say.
async fn current_scopes(http: &reqwest::Client, base: &str, token: &str) -> Option<String> {
    let url = format!("{base}/admin/api/{API_VERSION}/graphql.json");
    let request = http
        .post(&url)
        .header("X-Shopify-Access-Token", token)
        .json(&json!({ "query": "{ currentAppInstallation { accessScopes { handle } } }" }));
    let (status, body) = send(NAME, request).await.ok()?;
    if status != StatusCode::OK {
        return None;
    }
    let handles: Vec<&str> = body["data"]["currentAppInstallation"]["accessScopes"]
        .as_array()?
        .iter()
        .filter_map(|scope| scope["handle"].as_str())
        .collect();
    (!handles.is_empty()).then(|| handles.join(","))
}

/// Pages of search results looked through for one order number.
const LOOKUP_PAGES: usize = 10;

/// The order with this order number, if the shop has one.
async fn fetch_one(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    query: &OrdersQuery,
    number: &str,
) -> Result<Option<Value>, Failure> {
    // Quoted, so names with spaces, dots or slashes are one search term.
    let quoted = number.replace('\\', "\\\\").replace('"', "\\\"");
    let search = format!("name:\"{quoted}\"");
    // The search can also match similar names (1001 finds 10010, 10011...),
    // so pick the exact one, looking further than the first page.
    let name = format!("#{number}");
    let mut after: Option<String> = None;
    for _ in 0..LOOKUP_PAGES {
        let data = graphql(http, base, token, query, &search, after.as_deref()).await?;
        let orders = &data["orders"];
        let exact = orders["nodes"].as_array().and_then(|nodes| {
            nodes
                .iter()
                .find(|order| {
                    let found = order["name"].as_str().unwrap_or_default();
                    found.eq_ignore_ascii_case(&name) || found.eq_ignore_ascii_case(number)
                })
                .cloned()
        });
        if exact.is_some() {
            return Ok(exact);
        }
        let more = orders["pageInfo"]["hasNextPage"].as_bool() == Some(true);
        match orders["pageInfo"]["endCursor"].as_str() {
            Some(cursor) if more => after = Some(cursor.to_string()),
            _ => break,
        }
    }
    Ok(None)
}

/// Run the orders query and return its `data`.
async fn graphql(
    http: &reqwest::Client,
    base: &str,
    token: &str,
    query: &OrdersQuery,
    search: &str,
    after: Option<&str>,
) -> Result<Value, Failure> {
    let url = format!("{base}/admin/api/{API_VERSION}/graphql.json");
    let mut throttled = 0;
    loop {
        let request = http
            .post(&url)
            .header("X-Shopify-Access-Token", token)
            // Values travel as variables, never pasted into the query text.
            .json(&json!({
                "query": query.text(),
                "variables": { "search": search, "after": after },
            }));
        let (status, body) = send(NAME, request).await.map_err(Failure::Api)?;

        if status == StatusCode::UNAUTHORIZED {
            return Err(Failure::Unauthorized);
        }
        // Shopify reports many failures inside a 200 response.
        if let Some(errors) = body["errors"].as_array()
            && let Some(now) = query.step_down_if_refused(errors)
        {
            let without = match now {
                Protected::Address => "the buyer's name",
                _ => "the buyer's name and shipping address",
            };
            tracing::warn!(
                "{NAME}: the app is not approved for protected customer data; \
                 fetching orders without {without}"
            );
            continue;
        }
        if let Some(error) = body["errors"].as_array().and_then(|errors| errors.first()) {
            let code = error["extensions"]["code"].as_str().unwrap_or("error");
            // Shopify allows each app a budget of query points per store,
            // refilled every second; a short wait is enough.
            if code == "THROTTLED" && throttled < THROTTLE_RETRIES {
                throttled += 1;
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            let message = error["message"].as_str().unwrap_or("no message");
            return Err(Failure::Api(upstream(NAME, format!("{code}: {message}"))));
        }
        if status != StatusCode::OK {
            let detail = body["errors"].as_str().unwrap_or("no message");
            return Err(Failure::Api(upstream(
                NAME,
                format!("{detail} (HTTP {})", status.as_u16()),
            )));
        }
        return Ok(body["data"].clone());
    }
}

/// `true` if Shopify refused the access token (401) and a new one can be had.
/// A stored token can stop working before its expiry: the seller reinstalled
/// the app, or the token came from the mock.
fn rejected<T>(result: &Result<T, Failure>, account: &Account) -> bool {
    matches!(result, Err(Failure::Unauthorized)) && !matches!(account.auth, Auth::PermanentToken(_))
}

/// Drop the stored access token and get a new one from Shopify.
async fn renewed_token(state: &AppState, account: &Account) -> Result<String, ApiError> {
    tracing::warn!("{NAME}: the stored access token was rejected; getting a new one");
    clear_token(state, account).await;
    access_token(state, account, true).await
}

async fn clear_token(state: &AppState, account: &Account) {
    let cleared = sqlx::query(
        "UPDATE shopify_cred
            SET access_token_enc = NULL, access_token_expires_at = NULL
          WHERE id = $1 AND access_token_expires_at IS NOT NULL",
    )
    .bind(&account.id)
    .execute(&state.db_pool)
    .await;
    if let Err(err) = cleared {
        tracing::error!("{NAME}: could not clear the rejected token: {err}");
    }
}

/// Turn a failed call into our error. A token rejected even after it was
/// renewed is dropped, so the next request starts clean.
async fn api_error(state: &AppState, account: &Account, failure: Failure) -> ApiError {
    let Failure::Unauthorized = failure else {
        let Failure::Api(err) = failure else {
            unreachable!()
        };
        return err;
    };
    if matches!(account.auth, Auth::PermanentToken(_)) {
        return upstream(
            NAME,
            "the access token was rejected; connect the store again",
        );
    }

    clear_token(state, account).await;
    upstream(
        NAME,
        "Shopify rejected the access token, even a newly issued one. Check that the app \
         is installed on the store and has the read_orders scope",
    )
}

// ---------------------------------------------------------------------------
// Credentials and access token
// ---------------------------------------------------------------------------

/// How this store's access token is obtained.
enum Auth {
    /// The seller authorized our Shopify app; the token is renewed with the
    /// store's refresh token.
    AppInstall {
        /// The stored access token, if it is still valid for a while.
        access_token: Option<String>,
    },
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
    /// The scopes the store granted, if known.
    scopes: Option<String>,
    auth: Auth,
}

/// The user's active Shopify store, or `None` if none is connected.
async fn load_account(state: &AppState, user_id: &str) -> Result<Option<Account>, ApiError> {
    let row = sqlx::query(
        "SELECT id, shop_domain, client_id, client_secret_enc, auth_status, scopes, is_mock,
                refresh_token_enc IS NOT NULL AS oauth,
                -- A permanent token has no expiry. A temporary token is only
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

    // Real credentials never go to the mock, and mock ones never to Shopify.
    // Checked before anything is sent or changed.
    match (
        row.try_get::<bool, _>("is_mock")?,
        state.config.shopify_mock,
    ) {
        (false, true) => {
            return Err(ApiError::BadRequest(
                "shopify: this user's store is connected to the real Shopify, but the server \
                 runs with SHOPIFY_MOCK=true. Turn SHOPIFY_MOCK off to fetch its orders \
                 (nothing was changed)"
                    .to_string(),
            ));
        }
        (true, false) => {
            return Err(ApiError::NotConnected(
                "shopify: this user's store was connected to the mock Shopify only. Connect \
                 it again with POST /api/shopify/connect"
                    .to_string(),
            ));
        }
        _ => {}
    }
    if row.try_get::<String, _>("auth_status")? != "authorized" {
        return Err(reauthorize());
    }

    let key = &state.config.credential_key;
    let access_token = match row.try_get::<Option<Vec<u8>>, _>("access_token_enc")? {
        Some(stored) => Some(crypto::decrypt(key, &stored)?),
        None => None,
    };
    let client_id: Option<String> = row.try_get("client_id")?;
    let client_secret: Option<Vec<u8>> = row.try_get("client_secret_enc")?;
    let oauth: bool = row.try_get("oauth")?;

    let auth = match (client_id, client_secret, access_token) {
        (Some(client_id), Some(client_secret), access_token) => Auth::ClientCredentials {
            client_id,
            client_secret: crypto::decrypt(key, &client_secret)?,
            access_token,
        },
        (_, _, access_token) if oauth => Auth::AppInstall { access_token },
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
        scopes: row.try_get("scopes")?,
        auth,
    }))
}

/// The access token to use: the stored one while it is valid, otherwise a
/// new one from Shopify (then stored, encrypted). `renew` skips the stored one.
async fn access_token(
    state: &AppState,
    account: &Account,
    renew: bool,
) -> Result<String, ApiError> {
    let (client_id, client_secret) = match &account.auth {
        Auth::PermanentToken(token) => return Ok(token.clone()),
        Auth::AppInstall { .. } if renew => return oauth::refresh(state, &account.id).await,
        Auth::ClientCredentials {
            client_id,
            client_secret,
            ..
        } if renew => (client_id, client_secret),
        Auth::AppInstall {
            access_token: Some(token),
        }
        | Auth::ClientCredentials {
            access_token: Some(token),
            ..
        } => return Ok(token.clone()),
        Auth::AppInstall { access_token: None } => return oauth::refresh(state, &account.id).await,
        Auth::ClientCredentials {
            client_id,
            client_secret,
            ..
        } => (client_id, client_secret),
    };

    let form = [
        ("grant_type", "client_credentials"),
        ("client_id", client_id.as_str()),
        ("client_secret", client_secret.as_str()),
    ];
    let base = api_base(&state.config, &account.shop_domain);
    let tokens = match oauth::request_token(&state.http_client, &base, &form).await {
        Ok(tokens) => tokens,
        Err(oauth::TokenError::Rejected(reason)) if reason.contains("not installed") => {
            return Err(upstream(
                NAME,
                format!(
                    "the app is not installed on {}. In the Shopify Dev Dashboard, open the \
                     app, release a version with the read_orders scope and install it on \
                     this store ({reason})",
                    account.shop_domain
                ),
            ));
        }
        Err(oauth::TokenError::Rejected(reason)) => {
            return Err(upstream(
                NAME,
                format!("could not get an access token: {reason}"),
            ));
        }
        Err(oauth::TokenError::Failed(err)) => return Err(err),
    };

    sqlx::query(
        "UPDATE shopify_cred
            SET access_token_enc = $2,
                access_token_expires_at = now() + make_interval(secs => $3),
                scopes = COALESCE(NULLIF($4, ''), scopes)
          WHERE id = $1",
    )
    .bind(&account.id)
    .bind(crypto::encrypt(
        &state.config.credential_key,
        &tokens.access_token,
    )?)
    .bind(tokens.expires_in.unwrap_or(86399.0))
    .bind(&tokens.scope)
    .execute(&state.db_pool)
    .await?;

    Ok(tokens.access_token)
}

/// The error for a user with no Shopify store connected.
fn not_connected() -> ApiError {
    ApiError::NotConnected(
        "shopify is not connected for this user. Connect the store with \
         POST /api/shopify/connect"
            .to_string(),
    )
}

/// The error for a store whose authorization ran out or was withdrawn.
fn reauthorize() -> ApiError {
    ApiError::NotConnected(
        "shopify: the store's authorization has expired or was revoked. Connect it again \
         with POST /api/shopify/connect"
            .to_string(),
    )
}

/// "https://my-store.myshopify.com", or a stand-in server (the built-in mock,
/// or the one a test names in SHOPIFY_API_URL).
fn api_base(config: &AppConfig, shop_domain: &str) -> String {
    match (&config.shopify_mock_url, &config.shopify_api_url) {
        (Some(mock_url), _) => format!("{mock_url}/{shop_domain}"),
        (None, Some(test_url)) => test_url.clone(),
        (None, None) => format!("https://{shop_domain}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "shpat_mock_test";

    #[test]
    fn a_date_range_covers_whole_days_in_india() {
        let from = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let to = NaiveDate::from_ymd_opt(2026, 11, 21).unwrap();
        assert_eq!(
            date_search(from, to),
            "created_at:>='2026-11-19T18:30:00Z' created_at:<='2026-11-21T18:29:59Z'"
        );
    }

    #[tokio::test]
    async fn a_date_range_fetch_follows_every_page() {
        let base = mock::spawn("secret").await;
        let http = reqwest::Client::new();
        // The mock holds three orders and serves two per page.
        let (orders, complete) = fetch_all(
            &http,
            &base,
            TOKEN,
            &OrdersQuery::new(None),
            "created_at:>='x'",
        )
        .await
        .unwrap();
        assert!(complete);
        let names: Vec<&str> = orders.iter().filter_map(|o| o["name"].as_str()).collect();
        assert_eq!(names, ["#1001", "#1002", "#1003"]);

        let ids: Vec<String> = orders
            .iter()
            .map(|o| convert::to_common(o).order_id)
            .collect();
        assert_eq!(ids, ["1001", "1002", "1003"]);
    }

    #[tokio::test]
    async fn orders_still_come_when_the_address_is_refused() {
        let base = mock::spawn("secret").await;
        let http = reqwest::Client::new();
        let query = OrdersQuery::new(None);
        let (orders, complete) = fetch_all(
            &http,
            &base,
            "shpat_mock_test_no_address",
            &query,
            "created_at:>='x'",
        )
        .await
        .unwrap();
        assert!(complete);
        assert_eq!(orders.len(), 3);
        // Every page after the refusal went without name and address.
        assert_eq!(query.protected(), Protected::Nothing);
        assert!(!query.text().contains("shippingAddress"));

        // Approved for addresses but not for names: only the name goes.
        let query = OrdersQuery::new(None);
        let (orders, _) = fetch_all(
            &http,
            &base,
            "shpat_mock_test_no_name",
            &query,
            "created_at:>='x'",
        )
        .await
        .unwrap();
        assert_eq!(orders.len(), 3);
        assert_eq!(query.protected(), Protected::Address);

        // An approved app keeps asking for both.
        let query = OrdersQuery::new(None);
        fetch_all(&http, &base, TOKEN, &query, "created_at:>='x'")
            .await
            .unwrap();
        assert_eq!(query.protected(), Protected::Everything);
    }

    #[tokio::test]
    async fn an_order_is_found_by_its_number() {
        let base = mock::spawn("secret").await;
        let http = reqwest::Client::new();
        let order = fetch_one(&http, &base, TOKEN, &OrdersQuery::new(None), "1002")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(order["name"], "#1002");
        assert!(
            fetch_one(&http, &base, TOKEN, &OrdersQuery::new(None), "9999")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn an_order_name_with_a_prefix_or_odd_characters_is_quoted() {
        let base = mock::spawn("secret").await;
        let http = reqwest::Client::new();
        // The mock strips the quotes, so a quoted name still finds the order.
        let order = fetch_one(&http, &base, TOKEN, &OrdersQuery::new(None), "1003")
            .await
            .unwrap();
        assert_eq!(order.unwrap()["name"], "#1003");
        assert!(
            fetch_one(
                &http,
                &base,
                TOKEN,
                &OrdersQuery::new(None),
                "ESD/1001 \"x\""
            )
            .await
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn the_query_asks_only_for_granted_fields() {
        let plain = orders_query(Some("read_orders"), Protected::Nothing);
        assert!(!plain.contains("fulfillments") && !plain.contains("fulfillmentOrders"));
        // Unknown scopes: nothing that could be refused.
        assert_eq!(orders_query(None, Protected::Nothing), plain);
        assert!(orders_query(None, Protected::Address).contains("shippingAddress {"));
        assert!(!orders_query(None, Protected::Address).contains("billingAddress"));
        let everything = orders_query(None, Protected::Everything);
        assert!(everything.contains("billingAddress { name firstName"));
        assert!(everything.contains("\n      email\n      phone"));
        // The town-level step asks for no street, name, e-mail or phone.
        let town = orders_query(None, Protected::Address);
        assert!(town.contains("shippingAddress { city province provinceCode zip countryCodeV2 }"));
        assert!(
            !town.contains("address1")
                && !town.contains("email")
                && !town.contains("billingAddress")
        );
        // Product and variant records only with read_products.
        assert!(!plain.contains("product { id }"));
        assert!(
            orders_query(Some("read_orders,read_products"), Protected::Nothing)
                .contains("product { id }")
        );

        let located = orders_query(Some("read_orders, read_locations"), Protected::Nothing);
        assert!(!located.contains("customer {"));
        let account = Some("read_orders,read_customers");
        assert!(
            orders_query(account, Protected::Everything)
                .contains("customer { id displayName email phone }")
        );
        // Names refused: the account name goes too.
        assert!(!orders_query(account, Protected::Address).contains("customer {"));
        assert!(!orders_query(None, Protected::Everything).contains("customer {"));
        assert!(located.contains("fulfillments(") && !located.contains("fulfillmentOrders"));

        let both = orders_query(
            Some("read_orders,read_locations,read_merchant_managed_fulfillment_orders"),
            Protected::Nothing,
        );
        assert!(both.contains("fulfillments(") && both.contains("fulfillmentOrders"));
    }

    fn account(scopes: Option<&str>) -> Account {
        Account {
            id: "s-01".to_string(),
            shop_domain: "my-store.myshopify.com".to_string(),
            scopes: scopes.map(str::to_string),
            auth: Auth::PermanentToken(TOKEN.to_string()),
        }
    }

    #[test]
    fn ranges_older_than_60_days_need_read_all_orders() {
        let today = Utc::now().with_timezone(&ist()).date_naive();
        let old = today - chrono::Duration::days(90);
        let recent = today - chrono::Duration::days(30);

        assert!(check_history_limit(&account(Some("read_orders")), old).is_err());
        assert!(check_history_limit(&account(Some("read_orders")), recent).is_ok());
        assert!(check_history_limit(&account(Some("read_orders,read_all_orders")), old).is_ok());
        // Unknown scopes (a permanent token): not refused.
        assert!(check_history_limit(&account(None), old).is_ok());
    }

    #[tokio::test]
    async fn a_rejected_token_is_reported_as_unauthorized() {
        let base = mock::spawn("secret").await;
        let result = fetch_all(
            &reqwest::Client::new(),
            &base,
            "wrong",
            &OrdersQuery::new(None),
            "x",
        )
        .await;
        assert!(matches!(result, Err(Failure::Unauthorized)));
    }
}

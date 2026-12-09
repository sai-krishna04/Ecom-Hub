//! Connecting a seller's store to our Shopify app (OAuth authorization code
//! grant), and keeping its access token fresh.
//!
//! ```text
//! 1. Frappe:   POST /api/shopify/connect { "shop": "my-store" }
//!              -> { "authorize_url": "https://my-store.myshopify.com/admin/oauth/authorize?..." }
//!              A random `state` is remembered (hashed) for 10 minutes.
//! 2. Seller:   opens authorize_url in a browser and approves the app.
//! 3. Shopify:  sends the browser to SHOPIFY_REDIRECT_URL
//!              GET /auth/shopify/callback?code=..&hmac=..&shop=..&state=..&timestamp=..
//!              We check the hmac (signed with the client secret, at most 15
//!              minutes old), the state and the shop, then show a page naming
//!              the OMS account that will receive the store.
//! 3b. Seller:  confirms: POST /auth/shopify/confirm. Only now is the code
//!              traded for tokens:
//!                POST https://{shop}/admin/oauth/access_token
//!                     client_id, client_secret, code, expiring=1
//!                -> { access_token (1 hour), refresh_token (90 days), scope, ... }
//! 4. Later:    when the access token is about to expire
//!                POST https://{shop}/admin/oauth/access_token
//!                     client_id, client_secret, grant_type=refresh_token, refresh_token
//!                -> a new access token AND a new refresh token; both are stored.
//!              A refused refresh token (401) marks the store
//!              'reauthorization_required': the seller must connect again.
//! ```
//!
//! Shopify requires expiring tokens (`expiring=1`) for every app created
//! from 1 December 2026.
//!
//! If the seller instead starts from Shopify (opening the app there), Shopify
//! calls the App URL, `GET /?shop=..&hmac=..`; for a store that is already
//! connected that re-authorizes it (step 2). A new store must be started from
//! the OMS.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::Duration,
};

use axum::{
    Form, Router,
    extract::{RawQuery, State},
    http::header,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::StatusCode;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    EntityTrait, QueryFilter, QueryOrder, TransactionTrait, sea_query::Expr,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{NAME, api_base, reauthorize};
use crate::{
    config::{AppConfig, ShopifyApp},
    crypto::Aad,
    entities::{organizations, shopify_cred, shopify_oauth_confirm, shopify_oauth_state, users},
    error::ApiError,
    marketplace::{Tenant, expiry_in, request_log, send_once, token_lock, upstream},
    state::AppState,
};

/// How long a seller has to approve the app after asking to connect.
const STATE_MINUTES: i64 = 10;

/// Who asked to connect a store: the user and their organization.
pub struct Requester<'a> {
    pub user_id: &'a str,
    pub org_id: &'a str,
}

/// The routes Shopify and the seller's browser call. They carry no API
/// secret; the hmac and the state protect them instead.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(install))
        .route("/auth/shopify", get(install))
        .route("/auth/shopify/callback", get(callback))
        .route("/auth/shopify/confirm", post(confirm))
}

// ---------------------------------------------------------------------------
// Step 1: the address where the seller approves the app
// ---------------------------------------------------------------------------

/// Remember that this user (for their organization) wants to connect `shop`
/// and return the Shopify address where the seller approves it.
///
/// Whether the store is already connected elsewhere is not checked here (it
/// would tell any caller which stores use the OMS); it is checked once the
/// store's owner has approved the app, in `confirm`.
pub async fn begin(
    db: &DatabaseConnection,
    config: &AppConfig,
    requester: Requester<'_>,
    shop: &str,
) -> Result<String, ApiError> {
    let app = app(config)?;
    let shop = normalize_shop(shop)?;

    // 32 random bytes; only the hash is stored, like an API secret.
    let state = random_hex()?;

    shopify_oauth_state::Entity::delete_many()
        .filter(shopify_oauth_state::Column::ExpiresAt.lt(Utc::now()))
        .exec(db)
        .await?;
    shopify_oauth_state::ActiveModel {
        state_hash: Set(hash(&state)),
        user_id: Set(requester.user_id.to_string()),
        org_id: Set(requester.org_id.to_string()),
        shop_domain: Set(shop.clone()),
        expires_at: Set(Utc::now() + chrono::Duration::minutes(STATE_MINUTES)),
        ..Default::default()
    }
    .insert(db)
    .await?;

    authorize_url(app, &authorize_base(config, app, &shop), &state)
}

fn authorize_url(app: &ShopifyApp, base: &str, state: &str) -> Result<String, ApiError> {
    reqwest::Url::parse_with_params(
        &format!("{base}/admin/oauth/authorize"),
        [
            ("client_id", app.client_id.as_str()),
            ("scope", app.scopes.as_str()),
            ("redirect_uri", app.redirect_url.as_str()),
            ("state", state),
        ],
    )
    .map(String::from)
    .map_err(|err| {
        tracing::error!("{NAME}: could not build the authorize URL: {err}");
        ApiError::Internal
    })
}

/// The app's credentials, or an error saying they are not set.
pub fn app(config: &AppConfig) -> Result<&ShopifyApp, ApiError> {
    config.shopify_app.as_ref().ok_or_else(|| {
        ApiError::NotConfigured(
            "the Shopify app is not configured on the server: set SHOPIFY_CLIENT_ID, \
             SHOPIFY_CLIENT_SECRET and SHOPIFY_APP_URL"
                .to_string(),
        )
    })
}

/// Where the seller's browser goes to approve the app. Unlike `api_base`
/// this address must be reachable from the browser, not only from the server.
fn authorize_base(config: &AppConfig, app: &ShopifyApp, shop: &str) -> String {
    if config.shopify_mock {
        format!("{}/mock/shopify/{shop}", app.app_url)
    } else {
        api_base(config, shop)
    }
}

// ---------------------------------------------------------------------------
// App URL: the seller opened the app from Shopify
// ---------------------------------------------------------------------------

async fn install(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    let params = query_params(query.as_deref())?;
    let Some(shop) = params.get("shop") else {
        return Ok(Html("<p>ESSDEE OMS is running.</p>").into_response());
    };
    let app = app(&state.config)?;
    verify_hmac(&app.client_secret, &params)?;
    let shop = checked_shop(shop)?;

    // Shopify tells us the store, not which organization it belongs to. Only
    // a store already connected (and active, for an active user of an active
    // organization) is re-authorized from here; a new store must be started
    // from the OMS, so that a pending request by some other organization can
    // never be completed by the store's owner opening the app.
    let connected = shopify_cred::Entity::find()
        .filter(shopify_cred::Column::ShopDomain.eq(&shop))
        .filter(shopify_cred::Column::IsActive.eq(true))
        .one(&state.db)
        .await?;
    let requester = match connected {
        Some(row) => active_member(&state.db, row.user_id.as_deref(), &row.org_id).await?,
        None => None,
    };
    let Some((user_id, org_id)) = requester else {
        return Ok(page(
            StatusCode::OK,
            "Connect from ESSDEE OMS",
            &format!(
                "<p>{} is not connected to ESSDEE OMS yet. Start the connection from the \
                 OMS, then open the link it gives you.</p>",
                escape(&shop)
            ),
        ));
    };

    let requester = Requester {
        user_id: &user_id,
        org_id: &org_id,
    };
    let url = begin(&state.db, &state.config, requester, &shop).await?;
    Ok(Redirect::to(&url).into_response())
}

/// The user, if they are active and belong to this active organization.
async fn active_member(
    db: &DatabaseConnection,
    user_id: Option<&str>,
    org_id: &str,
) -> Result<Option<(String, String)>, ApiError> {
    let Some(user_id) = user_id else {
        return Ok(None);
    };
    let user = users::Entity::find_by_id(user_id.to_string())
        .filter(users::Column::OrgId.eq(org_id))
        .filter(users::Column::IsActive.eq(true))
        .one(db)
        .await?;
    let org = organizations::Entity::find_by_id(org_id.to_string())
        .filter(organizations::Column::IsActive.eq(true))
        .one(db)
        .await?;
    Ok(user.zip(org).map(|(user, org)| (user.id, org.id)))
}

/// The query's parameters, refusing a name given twice: the signature covers
/// one value per name, and a second one must not slip past it.
fn query_params(query: Option<&str>) -> Result<BTreeMap<String, String>, ApiError> {
    let mut params = BTreeMap::new();
    for (name, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        if params
            .insert(name.into_owned(), value.into_owned())
            .is_some()
        {
            return Err(ApiError::Forbidden(
                "the request was not signed by Shopify".to_string(),
            ));
        }
    }
    Ok(params)
}

// ---------------------------------------------------------------------------
// Step 3: Shopify sends the seller back; they confirm the OMS account
// ---------------------------------------------------------------------------

/// How long the person has to confirm, once Shopify sent them back.
const CONFIRM_MINUTES: i64 = 5;

async fn callback(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    let params = query_params(query.as_deref())?;
    let app = app(&state.config)?;

    // 1. The request really comes from Shopify, for a real shop address.
    verify_hmac(&app.client_secret, &params)?;
    let param = |name: &str| params.get(name).map(String::as_str).unwrap_or_default();
    let shop = checked_shop(param("shop"))?;
    if param("code").is_empty() {
        return Err(ApiError::BadRequest("code is missing".to_string()));
    }

    // 2. It answers a request we started. The state works once: it is deleted
    //    as it is read.
    let pending = shopify_oauth_state::Entity::delete_many()
        .filter(shopify_oauth_state::Column::StateHash.eq(hash(param("state"))))
        .filter(shopify_oauth_state::Column::ExpiresAt.gt(Utc::now()))
        .exec_with_returning(&state.db)
        .await?
        .into_iter()
        .next();
    let (user_id, org_id) = match pending {
        Some(row) if row.shop_domain == shop => (row.user_id, row.org_id),
        _ => {
            tracing::warn!("{NAME}: callback with an unknown, used or expired state");
            return Err(ApiError::Forbidden(
                "this authorization link is unknown or has expired; start the connection again"
                    .to_string(),
            ));
        }
    };

    // 3. Ask the person in the browser to confirm which OMS account gets the
    //    store. Whoever created the link may not be the store's owner: without
    //    this step, opening someone else's link would silently hand them the
    //    store's orders.
    let Some(account) = users::Entity::find_by_id(user_id.clone())
        .filter(users::Column::OrgId.eq(&org_id))
        .filter(users::Column::IsActive.eq(true))
        .one(&state.db)
        .await?
    else {
        return Err(ApiError::Forbidden(
            "the OMS account that started this connection is no longer active".to_string(),
        ));
    };
    let org_name = organizations::Entity::find_by_id(org_id.clone())
        .one(&state.db)
        .await?
        .map(|org| org.name)
        .unwrap_or_default();
    let token = random_hex()?;
    let confirm_hash = hash(&token);
    shopify_oauth_confirm::Entity::delete_many()
        .filter(shopify_oauth_confirm::Column::ExpiresAt.lt(Utc::now()))
        .exec(&state.db)
        .await?;
    let row_id = hex::encode(&confirm_hash);
    let aad = Aad::new(&org_id, "shopify_oauth_confirm", &row_id, "code_enc");
    shopify_oauth_confirm::ActiveModel {
        confirm_hash: Set(confirm_hash),
        user_id: Set(user_id.clone()),
        org_id: Set(org_id.clone()),
        shop_domain: Set(shop.clone()),
        code_enc: Set(state.config.keyring.seal(param("code"), aad)?),
        expires_at: Set(Utc::now() + chrono::Duration::minutes(CONFIRM_MINUTES)),
        ..Default::default()
    }
    .insert(&state.db)
    .await?;

    let name = account.name;
    let email = account.email;
    Ok(page(
        StatusCode::OK,
        "Confirm the connection",
        &format!(
            "<p>Connect the Shopify store <b>{shop}</b> to this ESSDEE OMS organization?</p>\
             <p><b>{org}</b><br>asked for by {name} &lt;{email}&gt;</p>\
             <p>Everyone in that organization will be able to read the store's orders. \
             Only continue if it is yours or you trust it.</p>\
             <form method=\"post\" action=\"/auth/shopify/confirm\">\
               <input type=\"hidden\" name=\"token\" value=\"{token}\">\
               <button type=\"submit\">Connect</button>\
             </form>\
             <p>Not yours? Close this window; nothing will be connected.</p>",
            shop = escape(&shop),
            org = escape(&org_name),
            name = escape(&name),
            email = escape(&email),
        ),
    ))
}

#[derive(Deserialize)]
struct ConfirmForm {
    token: String,
}

async fn confirm(
    State(state): State<AppState>,
    Form(form): Form<ConfirmForm>,
) -> Result<Response, ApiError> {
    let pending = shopify_oauth_confirm::Entity::delete_many()
        .filter(shopify_oauth_confirm::Column::ConfirmHash.eq(hash(&form.token)))
        .filter(shopify_oauth_confirm::Column::ExpiresAt.gt(Utc::now()))
        .exec_with_returning(&state.db)
        .await?
        .into_iter()
        .next();
    let Some(pending) = pending else {
        return Err(ApiError::Forbidden(
            "this confirmation is unknown or has expired; start the connection again".to_string(),
        ));
    };
    // The calls to Shopify below are logged for this organization and user.
    let tenant = Tenant {
        org_id: pending.org_id.clone(),
        user_id: pending.user_id.clone(),
        seller: Some(pending.shop_domain.clone()),
    };
    request_log::scope(&tenant, "shopify_connect", connect_store(&state, pending)).await
}

/// Trade the approved code for tokens and store them for the organization.
async fn connect_store(
    state: &AppState,
    pending: shopify_oauth_confirm::Model,
) -> Result<Response, ApiError> {
    let app = app(&state.config)?;
    let keys = &state.config.keyring;
    let (user_id, org_id, shop) = (pending.user_id, pending.org_id, pending.shop_domain);
    let row_id = hex::encode(&pending.confirm_hash);
    let code = keys.open(
        &pending.code_enc,
        Aad::new(&org_id, "shopify_oauth_confirm", &row_id, "code_enc"),
    )?;

    // Where the store stands now: connected to this organization, turned off
    // here by an administrator, or connected to another organization.
    let existing = shopify_cred::Entity::find()
        .filter(shopify_cred::Column::ShopDomain.eq(&shop))
        .order_by_desc(shopify_cred::Column::IsActive)
        .all(&state.db)
        .await?;
    let active = existing.iter().find(|row| row.is_active);
    if active.is_some_and(|row| row.org_id != org_id) {
        return Err(ApiError::BadRequest(format!(
            "{shop} is connected to another organization; it was left as it is"
        )));
    }
    if active.is_none()
        && existing
            .iter()
            .any(|row| row.org_id == org_id && !row.is_active)
    {
        return Err(ApiError::BadRequest(format!(
            "{shop} was turned off on the server for this organization; ask the \
             administrator to turn it on again (nothing was changed)"
        )));
    }

    // In mock mode, never replace a real connection with a mock one.
    let mock = state.config.shopify_mock;
    if mock && active.is_some_and(|row| !row.is_mock) {
        return Err(ApiError::BadRequest(
            "this store has a real Shopify connection; SHOPIFY_MOCK is on, so it was left \
             as it is"
                .to_string(),
        ));
    }

    // Trade the code for tokens.
    let base = api_base(&state.config, &shop);
    let form = [
        ("client_id", app.client_id.as_str()),
        ("client_secret", app.client_secret.as_str()),
        ("code", code.as_str()),
        ("expiring", "1"),
    ];
    let tokens = match request_token(&state.http_client, &base, &form).await {
        Ok(tokens) => tokens,
        Err(TokenError::Rejected(reason)) => {
            return Err(upstream(
                NAME,
                format!("could not get an access token: {reason}. Start the connection again"),
            ));
        }
        Err(TokenError::Failed(err)) => return Err(err),
    };
    if let Some(missing) = missing_scope(&app.scopes, &tokens.scope) {
        return Err(upstream(
            NAME,
            format!("the store did not grant the {missing} permission"),
        ));
    }

    // Store them, sealed. Connecting again replaces what was stored.
    let tx = state.db.begin().await?;
    let id = match active {
        Some(row) => row.id.clone(),
        None => new_id(&tx).await?,
    };
    let aad = |column| Aad::new(&org_id, "shopify_cred", &id, column);
    let refresh_token_enc = match &tokens.refresh_token {
        Some(token) => Some(keys.seal(token, aad("refresh_token_enc"))?),
        None => None,
    };
    let row = shopify_cred::ActiveModel {
        id: Set(id.clone()),
        org_id: Set(org_id.clone()),
        user_id: Set(Some(user_id.clone())),
        shop_domain: Set(shop.clone()),
        scopes: Set(Some(tokens.scope.clone())),
        access_token_enc: Set(Some(
            keys.seal(&tokens.access_token, aad("access_token_enc"))?,
        )),
        // Without a refresh token Shopify issued a token that never expires
        // (only possible for apps created before December 2026).
        access_token_expires_at: Set(tokens
            .refresh_token
            .as_ref()
            .and(tokens.expires_in)
            .map(expiry_in)),
        refresh_token_enc: Set(refresh_token_enc),
        refresh_token_expires_at: Set(tokens
            .refresh_token
            .as_ref()
            .map(|_| expiry_in(tokens.refresh_token_expires_in.unwrap_or(7_776_000.0)))),
        client_id: Set(None),
        client_secret_enc: Set(None),
        auth_status: Set("authorized".to_string()),
        is_mock: Set(mock),
        is_active: Set(true),
        ..Default::default()
    };
    let stored = if active.is_some() {
        row.update(&tx).await.map(|_| ())
    } else {
        row.insert(&tx).await.map(|_| ())
    };
    match stored {
        Ok(()) => tx.commit().await?,
        // Another organization connected it in the same moment.
        Err(err) if err.to_string().contains("shopify_cred_active_shop_key") => {
            return Err(ApiError::BadRequest(format!(
                "{shop} is connected to another organization; it was left as it is"
            )));
        }
        Err(err) => return Err(err.into()),
    }

    tracing::info!("{NAME}: {shop} connected for organization {org_id} by {user_id}");
    Ok(page(
        StatusCode::OK,
        "Connected",
        &format!(
            "<p><b>{}</b> is connected to ESSDEE OMS. You can close this window.</p>",
            escape(&shop)
        ),
    ))
}

/// A new `shopify_cred` ID (s-01, s-02...), taken before the row is written
/// because its secrets are sealed to it.
pub async fn new_id(db: &impl ConnectionTrait) -> Result<String, ApiError> {
    let row = db
        .query_one_raw(sea_orm::Statement::from_string(
            db.get_database_backend(),
            "SELECT make_id('s', nextval('shopify_cred_id_seq')) AS id",
        ))
        .await?
        .ok_or(ApiError::Internal)?;
    Ok(row.try_get::<String>("", "id")?)
}

/// A small HTML page. It may not be shown inside another site's frame, so
/// the Connect button cannot be hidden under something else (clickjacking).
fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width\">\
         <title>{title}</title></head>\
         <body style=\"font-family:sans-serif;max-width:36em;margin:3em auto\">\
         <h3>{title}</h3>{body}</body></html>",
        title = escape(title)
    );
    (
        status,
        [
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'none'"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(html),
    )
        .into_response()
}

/// Text made safe to place inside HTML.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Step 4: a new access token from the refresh token
// ---------------------------------------------------------------------------

/// A valid access token for an OAuth store whose stored one has run out.
///
/// The refresh runs as its own task. Shopify retires the old refresh token
/// the moment it issues a new one, so the new pair must reach the database
/// even if the request that asked for it is dropped meanwhile (the browser
/// disconnected, a timeout): a task is not cancelled with its caller. On
/// shutdown, the server waits for requests in progress, and so for this.
pub async fn refresh(state: &AppState, org_id: &str, account_id: &str) -> Result<String, ApiError> {
    let task_state = state.clone();
    let (org, id) = (org_id.to_string(), account_id.to_string());
    tokio::spawn(async move { refresh_now(&task_state, &org, &id).await })
        .await
        .unwrap_or_else(|err| {
            tracing::error!("{NAME}: the token refresh stopped unexpectedly: {err}");
            Err(upstream(
                NAME,
                "could not renew the access token; try again",
            ))
        })
}

async fn refresh_now(state: &AppState, org_id: &str, account_id: &str) -> Result<String, ApiError> {
    let app = app(&state.config)?;
    let keys = &state.config.keyring;

    // One refresh per store at a time in this process: each one replaces the
    // refresh token. No database connection is held while waiting.
    let lock = token_lock(&format!("shopify_cred:{account_id}"));
    let _guard = lock.lock().await;

    let row = shopify_cred::Entity::find_by_id(account_id.to_string())
        .filter(shopify_cred::Column::OrgId.eq(org_id))
        .one(&state.db)
        .await?
        .ok_or_else(reauthorize)?;
    let aad = |column| Aad::new(org_id, "shopify_cred", account_id, column);

    // Another request refreshed while this one waited for the lock.
    if let Some(stored) = &row.access_token_enc
        && crate::marketplace::still_valid(row.access_token_expires_at)
    {
        return keys.open(stored, aad("access_token_enc"));
    }

    let shop = row.shop_domain.clone();
    let stored_refresh = row.refresh_token_enc.clone();
    let refresh_valid = row
        .refresh_token_expires_at
        .is_some_and(|at| at > Utc::now());

    let rejected = match (&stored_refresh, refresh_valid) {
        (Some(stored), true) => {
            let refresh_token = keys.open(stored, aad("refresh_token_enc"))?;
            let form = [
                ("client_id", app.client_id.as_str()),
                ("client_secret", app.client_secret.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
            ];
            let base = api_base(&state.config, &shop);
            match request_token(&state.http_client, &base, &form).await {
                Ok(tokens) => {
                    store_refreshed(state, org_id, account_id, stored, &tokens).await?;
                    return Ok(tokens.access_token);
                }
                // A network failure or a 5xx: the refresh token is still good.
                Err(TokenError::Failed(err)) => return Err(err),
                Err(TokenError::Rejected(reason)) => reason,
            }
        }
        _ => "the refresh token has expired".to_string(),
    };

    tracing::warn!("{NAME}: {shop} must be authorized again: {rejected}");
    // Only if the refresh token is still the one that was refused: another
    // server process may have replaced it meanwhile.
    let mut update = shopify_cred::Entity::update_many()
        .col_expr(
            shopify_cred::Column::AuthStatus,
            Expr::value("reauthorization_required"),
        )
        .col_expr(
            shopify_cred::Column::AccessTokenEnc,
            Expr::value(Option::<Vec<u8>>::None),
        )
        .col_expr(
            shopify_cred::Column::AccessTokenExpiresAt,
            Expr::value(Option::<chrono::DateTime<Utc>>::None),
        )
        .filter(shopify_cred::Column::Id.eq(account_id))
        .filter(shopify_cred::Column::OrgId.eq(org_id));
    update = match &stored_refresh {
        Some(stored) => update.filter(shopify_cred::Column::RefreshTokenEnc.eq(stored.clone())),
        None => update.filter(shopify_cred::Column::RefreshTokenEnc.is_null()),
    };
    update.exec(&state.db).await?;
    Err(reauthorize())
}

/// Store a refreshed pair. Shopify has already retired the old refresh token,
/// so a failure here is logged loudly: the store would need connecting again.
async fn store_refreshed(
    state: &AppState,
    org_id: &str,
    account_id: &str,
    old_refresh_enc: &[u8],
    tokens: &TokenSet,
) -> Result<(), ApiError> {
    let keys = &state.config.keyring;
    let aad = |column| Aad::new(org_id, "shopify_cred", account_id, column);
    let mut update = shopify_cred::ActiveModel {
        access_token_enc: Set(Some(
            keys.seal(&tokens.access_token, aad("access_token_enc"))?,
        )),
        // Shopify says how long the token lasts; trust that.
        access_token_expires_at: Set(Some(expiry_in(tokens.expires_in.unwrap_or(3600.0)))),
        // A successful rotation proves the authorization is live, even if
        // another process marked it refused in the meantime.
        auth_status: Set("authorized".to_string()),
        ..Default::default()
    };
    if let Some(token) = &tokens.refresh_token {
        update.refresh_token_enc = Set(Some(keys.seal(token, aad("refresh_token_enc"))?));
        update.refresh_token_expires_at = Set(Some(expiry_in(
            tokens.refresh_token_expires_in.unwrap_or(7_776_000.0),
        )));
    }
    if !tokens.scope.is_empty() {
        update.scopes = Set(Some(tokens.scope.clone()));
    }
    let stored = shopify_cred::Entity::update_many()
        .set(update)
        .filter(shopify_cred::Column::Id.eq(account_id))
        .filter(shopify_cred::Column::OrgId.eq(org_id))
        .filter(shopify_cred::Column::RefreshTokenEnc.eq(old_refresh_enc.to_vec()))
        .exec(&state.db)
        .await;
    match stored {
        Ok(done) if done.rows_affected == 0 => {
            tracing::warn!("{NAME}: {account_id} was refreshed elsewhere meanwhile");
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(err) => {
            tracing::error!(
                "{NAME}: could not store the refreshed tokens of {account_id}; the store \
                 may need connecting again: {err}"
            );
            Err(err.into())
        }
    }
}

// ---------------------------------------------------------------------------
// The token endpoint
// ---------------------------------------------------------------------------

/// What `POST /admin/oauth/access_token` answers.
pub struct TokenSet {
    pub access_token: String,
    /// Comma-separated scopes the store granted.
    pub scope: String,
    /// Seconds; `None` for a token that never expires.
    pub expires_in: Option<f64>,
    pub refresh_token: Option<String>,
    pub refresh_token_expires_in: Option<f64>,
}

// Never prints a token.
impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &"[redacted]")
            .field("scope", &self.scope)
            .field("expires_in", &self.expires_in)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[redacted]"),
            )
            .field("refresh_token_expires_in", &self.refresh_token_expires_in)
            .finish()
    }
}

#[derive(Debug)]
pub enum TokenError {
    /// Shopify refused the code, the refresh token or the client secret.
    Rejected(String),
    /// Shopify could not be reached or failed; trying again may work.
    Failed(ApiError),
}

/// Call a shop's token endpoint. The same endpoint serves the code exchange,
/// the refresh and the client credentials grant; `form` says which.
pub async fn request_token(
    http: &reqwest::Client,
    base: &str,
    form: &[(&str, &str)],
) -> Result<TokenSet, TokenError> {
    let request = http
        .post(format!("{base}/admin/oauth/access_token"))
        .header("Accept", "application/json")
        // Shorter than the client's 30 s: a refresh waits on this.
        .timeout(Duration::from_secs(15))
        .form(form);
    // Never repeated once it reached Shopify: a one-time code or a rotating
    // refresh token would be spent by the first attempt.
    let (status, body) = send_once(NAME, request).await.map_err(TokenError::Failed)?;

    if let Some(access_token) = body["access_token"]
        .as_str()
        .filter(|_| status.is_success())
    {
        return Ok(TokenSet {
            access_token: access_token.to_string(),
            scope: body["scope"].as_str().unwrap_or_default().to_string(),
            expires_in: body["expires_in"].as_f64(),
            refresh_token: body["refresh_token"].as_str().map(str::to_string),
            refresh_token_expires_in: body["refresh_token_expires_in"].as_f64(),
        });
    }

    let reason = body["error_description"]
        .as_str()
        .or_else(|| body["error"].as_str())
        .unwrap_or("no reason given");
    let reason = format!("{reason} (HTTP {})", status.as_u16());
    if matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED) {
        Err(TokenError::Rejected(reason))
    } else {
        Err(TokenError::Failed(upstream(
            NAME,
            format!("could not get an access token: {reason}"),
        )))
    }
}

// ---------------------------------------------------------------------------
// Checks
// ---------------------------------------------------------------------------

/// The signature Shopify puts in `hmac`: HMAC-SHA256, keyed with the client
/// secret, over every other parameter as `key=value` sorted by key and
/// joined with `&`; written as hex.
pub fn sign(client_secret: &str, params: &BTreeMap<String, String>) -> String {
    hex::encode(mac(client_secret, params).finalize().into_bytes())
}

fn mac(client_secret: &str, params: &BTreeMap<String, String>) -> Hmac<Sha256> {
    // A BTreeMap is already sorted by key. As Shopify specifies, % and & are
    // escaped in names and values, and = in names, so that no value can
    // pose as a separator and shift what was signed.
    let escape = |text: &str, name: bool| {
        let text = text.replace('%', "%25").replace('&', "%26");
        if name { text.replace('=', "%3D") } else { text }
    };
    let message = params
        .iter()
        .filter(|(name, _)| name.as_str() != "hmac")
        .map(|(name, value)| format!("{}={}", escape(name, true), escape(value, false)))
        .collect::<Vec<_>>()
        .join("&");
    let mut mac = Hmac::<Sha256>::new_from_slice(client_secret.as_bytes())
        .expect("HMAC accepts a key of any length");
    mac.update(message.as_bytes());
    mac
}

/// How old a signed Shopify request may be. Shopify signs each redirect as
/// it sends it, so a real one is seconds old; this only allows for clock skew.
const MAX_SIGNATURE_AGE_SECONDS: i64 = 15 * 60;

fn verify_hmac(client_secret: &str, params: &BTreeMap<String, String>) -> Result<(), ApiError> {
    let presented = params.get("hmac").and_then(|hmac| hex::decode(hmac).ok());
    // A signature that is valid stays valid forever, so an old one (from a
    // log, a browser history or a proxy) must not be accepted again.
    let fresh = params
        .get("timestamp")
        .and_then(|timestamp| timestamp.parse::<i64>().ok())
        .is_some_and(|signed| {
            // abs_diff cannot overflow, whatever number was sent.
            chrono::Utc::now().timestamp().abs_diff(signed) <= MAX_SIGNATURE_AGE_SECONDS as u64
        });
    // `verify_slice` compares in constant time.
    match presented {
        Some(presented) if fresh && mac(client_secret, params).verify_slice(&presented).is_ok() => {
            Ok(())
        }
        _ => {
            tracing::warn!("{NAME}: rejected a request with a missing or wrong hmac");
            Err(ApiError::Forbidden(
                "the request was not signed by Shopify".to_string(),
            ))
        }
    }
}

/// "My-Store", "my-store.myshopify.com" or "https://my-store.myshopify.com/"
/// -> "my-store.myshopify.com".
pub fn normalize_shop(input: &str) -> Result<String, ApiError> {
    // A domain copied from a web page can carry spaces or invisible
    // characters (zero-width spaces and the like); none belong in a domain.
    let shop: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .filter(|c| !matches!(c, '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}'))
        .collect();
    let shop = shop.to_lowercase();
    let shop = shop
        .strip_prefix("https://")
        .or_else(|| shop.strip_prefix("http://"))
        .unwrap_or(&shop)
        .trim_end_matches('/');
    if shop.contains('.') {
        checked_shop(shop)
    } else {
        checked_shop(&format!("{shop}.myshopify.com"))
    }
}

/// Accepts only `{name}.myshopify.com`. The shop becomes the host we send the
/// client secret to, so nothing else may pass (for example
/// `my-store.myshopify.com.attacker.example`).
pub(super) fn checked_shop(shop: &str) -> Result<String, ApiError> {
    let valid = shop.strip_suffix(".myshopify.com").is_some_and(|name| {
        name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    });
    if valid {
        Ok(shop.to_string())
    } else {
        Err(ApiError::BadRequest(
            "shop must be a Shopify domain, for example my-store.myshopify.com".to_string(),
        ))
    }
}

/// The first requested scope the store did not grant, if any. A `write_`
/// scope includes its `read_` counterpart.
fn missing_scope(requested: &str, granted: &str) -> Option<String> {
    let granted: BTreeSet<&str> = granted.split(',').map(str::trim).collect();
    requested
        .split(',')
        .map(str::trim)
        .filter(|scope| !scope.is_empty())
        .find(|scope| {
            let write = scope
                .strip_prefix("read_")
                .map(|rest| format!("write_{rest}"));
            !granted.contains(scope) && !write.is_some_and(|write| granted.contains(write.as_str()))
        })
        .map(str::to_string)
}

/// 32 random bytes from the operating system, as 64 hex characters.
fn random_hex() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| {
        tracing::error!("{NAME}: could not get random bytes: {err}");
        ApiError::Internal
    })?;
    Ok(hex::encode(bytes))
}

fn hash(state: &str) -> Vec<u8> {
    Sha256::digest(state.as_bytes()).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marketplace::shopify::mock;

    fn params(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn test_app() -> ShopifyApp {
        ShopifyApp {
            client_id: "test-client-id".to_string(),
            client_secret: "test-client-secret".to_string(),
            app_url: "https://oms.example".to_string(),
            redirect_url: mock::TEST_REDIRECT.to_string(),
            scopes: "read_orders".to_string(),
        }
    }

    #[test]
    fn hmac_matches_a_known_signature() {
        // Computed independently:
        //   printf 'code=abc&shop=my-store.myshopify.com&state=xyz&timestamp=1700000000' \
        //     | openssl dgst -sha256 -hmac test-client-secret
        let mut query = params(&[
            ("timestamp", "1700000000"),
            ("state", "xyz"),
            ("shop", "my-store.myshopify.com"),
            ("code", "abc"),
        ]);
        let signature = sign("test-client-secret", &query);
        assert_eq!(
            signature,
            "e8b349fd66b7e7ad20254ce37940f13b5a385fd078df83481354b4fa311237f7"
        );

        // Correctly signed, but from 2023: too old to be accepted.
        query.insert("hmac".to_string(), signature);
        assert!(verify_hmac("test-client-secret", &query).is_err());
    }

    fn now() -> String {
        chrono::Utc::now().timestamp().to_string()
    }

    #[test]
    fn an_extreme_timestamp_is_refused_not_a_crash() {
        for extreme in [i64::MIN.to_string(), i64::MAX.to_string()] {
            let mut query = BTreeMap::new();
            query.insert("shop".to_string(), "my-store.myshopify.com".to_string());
            query.insert("timestamp".to_string(), extreme);
            let hmac = hex::encode(mac("secret", &query).finalize().into_bytes());
            query.insert("hmac".to_string(), hmac);
            assert!(verify_hmac("secret", &query).is_err());
        }
    }

    #[test]
    fn a_fresh_signature_is_accepted_and_one_without_timestamp_is_not() {
        let mut query = params(&[("code", "abc"), ("shop", "my-store.myshopify.com")]);
        query.insert("hmac".to_string(), sign("secret", &query));
        assert!(verify_hmac("secret", &query).is_err());

        query.remove("hmac");
        query.insert("timestamp".to_string(), now());
        query.insert("hmac".to_string(), sign("secret", &query));
        assert!(verify_hmac("secret", &query).is_ok());
    }

    #[test]
    fn html_is_escaped() {
        assert_eq!(
            escape("<b>\"A&B\"</b> 'x'"),
            "&lt;b&gt;&quot;A&amp;B&quot;&lt;/b&gt; &#39;x&#39;"
        );
    }

    #[test]
    fn hmac_rejects_tampering_a_wrong_secret_and_a_missing_signature() {
        let mut query = params(&[("code", "abc"), ("shop", "my-store.myshopify.com")]);
        query.insert("timestamp".to_string(), now());
        assert!(verify_hmac("secret", &query).is_err());

        query.insert("hmac".to_string(), sign("secret", &query));
        assert!(verify_hmac("secret", &query).is_ok());
        assert!(verify_hmac("another-secret", &query).is_err());

        query.insert("shop".to_string(), "evil.myshopify.com".to_string());
        assert!(verify_hmac("secret", &query).is_err());
    }

    #[test]
    fn shop_domains_are_normalized_and_checked() {
        for input in [
            "my-store",
            "My-Store.myshopify.com",
            " https://my-store.myshopify.com/ ",
            "\u{200B}my-store.myshopify.com\u{FEFF}\u{a0}",
        ] {
            assert_eq!(
                normalize_shop(input).ok().unwrap(),
                "my-store.myshopify.com"
            );
        }
        for input in [
            "",
            "my-store.example.com",
            "my-store.myshopify.com.attacker.example",
            "-store.myshopify.com",
            "my_store.myshopify.com",
            "my-store.myshopify.com/admin",
            "a@my-store.myshopify.com",
        ] {
            assert!(normalize_shop(input).is_err(), "{input} must be refused");
        }
    }

    #[test]
    fn authorize_url_carries_the_app_settings() {
        let url = authorize_url(&test_app(), "https://my-store.myshopify.com", "nonce").unwrap();
        assert_eq!(
            url,
            "https://my-store.myshopify.com/admin/oauth/authorize?client_id=test-client-id\
             &scope=read_orders\
             &redirect_uri=https%3A%2F%2Foms.example%2Fauth%2Fshopify%2Fcallback&state=nonce"
        );
    }

    #[test]
    fn granted_scopes_are_checked() {
        assert_eq!(missing_scope("read_orders", "read_orders"), None);
        assert_eq!(
            missing_scope("read_orders", "read_products,write_orders"),
            None
        );
        assert_eq!(
            missing_scope("read_orders,read_products", "read_orders"),
            Some("read_products".to_string())
        );
        assert_eq!(
            missing_scope("read_orders", ""),
            Some("read_orders".to_string())
        );
    }

    #[tokio::test]
    async fn code_exchange_returns_an_expiring_token_pair() {
        let base = mock::spawn("secret").await;
        let http = reqwest::Client::new();
        let form = [
            ("client_id", "id"),
            ("client_secret", "secret"),
            ("code", mock::CODE),
            ("expiring", "1"),
        ];
        let tokens = request_token(&http, &base, &form).await.unwrap();
        assert!(tokens.access_token.starts_with("shpat_mock_"));
        assert!(tokens.refresh_token.unwrap().starts_with("shprt_mock_"));
        assert_eq!(tokens.expires_in, Some(3600.0));
        assert_eq!(tokens.refresh_token_expires_in, Some(7776000.0));
        assert_eq!(tokens.scope, "read_orders");
    }

    #[tokio::test]
    async fn a_wrong_code_is_rejected() {
        let base = mock::spawn("secret").await;
        let form = [
            ("client_id", "id"),
            ("client_secret", "secret"),
            ("code", "wrong"),
        ];
        let result = request_token(&reqwest::Client::new(), &base, &form).await;
        assert!(matches!(result, Err(TokenError::Rejected(_))));
    }

    #[tokio::test]
    async fn refresh_rotates_both_tokens() {
        let base = mock::spawn("secret").await;
        let http = reqwest::Client::new();
        let old = "shprt_mock_old";
        let form = [
            ("client_id", "id"),
            ("client_secret", "secret"),
            ("grant_type", "refresh_token"),
            ("refresh_token", old),
        ];
        let tokens = request_token(&http, &base, &form).await.unwrap();
        assert!(tokens.access_token.starts_with("shpat_mock_"));
        assert_ne!(tokens.refresh_token.as_deref(), Some(old));
        assert!(tokens.refresh_token.is_some());
    }

    #[tokio::test]
    async fn an_expired_refresh_token_is_rejected_not_retried() {
        let base = mock::spawn("secret").await;
        let form = [
            ("client_id", "id"),
            ("client_secret", "secret"),
            ("grant_type", "refresh_token"),
            ("refresh_token", "shprt_expired"),
        ];
        match request_token(&reqwest::Client::new(), &base, &form).await {
            Err(TokenError::Rejected(reason)) => assert_eq!(reason, "invalid_request (HTTP 401)"),
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn an_unreachable_shop_is_a_failure_not_a_rejection() {
        // Port 9 on localhost: nothing listens there.
        let form = [
            ("client_id", "id"),
            ("client_secret", "secret"),
            ("code", "x"),
        ];
        let result = request_token(&reqwest::Client::new(), "http://127.0.0.1:9", &form).await;
        assert!(matches!(result, Err(TokenError::Failed(_))));
    }

    #[tokio::test]
    async fn the_mock_sends_the_browser_back_with_a_valid_signature() {
        let base = mock::spawn("test-client-secret").await;
        let url = authorize_url(&test_app(), &base, "nonce").unwrap();
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = http.get(url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);

        let location = response.headers()["location"].to_str().unwrap();
        let back = reqwest::Url::parse(location).unwrap();
        assert_eq!(back.path(), "/auth/shopify/callback");
        let query: BTreeMap<String, String> = back.query_pairs().into_owned().collect();
        assert_eq!(query["state"], "nonce");
        assert_eq!(query["code"], mock::CODE);
        assert_eq!(query["shop"], "mock-store.myshopify.com");
        assert!(verify_hmac("test-client-secret", &query).is_ok());
    }
    #[tokio::test]
    async fn the_mock_only_redirects_to_the_app_and_only_for_shopify_domains() {
        let base = mock::spawn("test-client-secret").await;
        let mock_root = base.trim_end_matches("/mock-store.myshopify.com");
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut other = test_app();
        other.redirect_url = "https://attacker.example/".to_string();
        let url = authorize_url(&other, &base, "nonce").unwrap();
        assert_eq!(
            http.get(url).send().await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );

        let url = authorize_url(&test_app(), &format!("{mock_root}/evil.example"), "n").unwrap();
        assert_eq!(
            http.get(url).send().await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );
    }
}

//! Connecting a Shopify store to the caller's organization through OAuth.
//!
//! ```text
//! POST /api/shopify/connect   { "shop": "my-store.myshopify.com" }
//!   -> { "authorize_url": "..." }   the seller opens this link and approves
//!
//! GET  /api/shopify/status[?shop=my-store]
//!   -> { "status": "authorized", "shop": "...", ..., "stores": [ ... ] }
//! ```
//!
//! An organization can connect several stores. `status` describes the one
//! named by `shop`, or the only one; `stores` lists them all.

use axum::{
    Extension, Json,
    extract::{Query, State},
};
use chrono::{DateTime, SecondsFormat, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth::AuthUser,
    entities::{shopify_cred, shopify_oauth_state},
    error::ApiError,
    marketplace::{Tenant, seller_label, shopify, shopify::oauth},
    state::AppState,
};

// Optional so that a missing value produces our JSON error instead of axum's
// plain-text rejection.
#[derive(Deserialize)]
pub struct ConnectBody {
    shop: Option<String>,
}

pub async fn connect(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Json(body): Json<ConnectBody>,
) -> Result<Json<Value>, ApiError> {
    let shop = body
        .shop
        .ok_or_else(|| ApiError::BadRequest("shop is required".to_string()))?;
    let shop = oauth::normalize_shop(&shop)?;
    let requester = oauth::Requester {
        user_id: &user.user_id,
        org_id: &user.org_id,
    };
    let authorize_url = oauth::begin(&state.db, &state.config, requester, &shop).await?;

    Ok(Json(json!({
        "user_id": user.user_id,
        "org_id": user.org_id,
        "shop": shop,
        "authorize_url": authorize_url,
        "message": "Open authorize_url in a browser within 10 minutes, signed in to Shopify \
                    as the store's owner, and approve the app.",
    })))
}

#[derive(Deserialize)]
pub struct StatusParams {
    shop: Option<String>,
}

/// The state of the organization's Shopify connection:
///
/// ```text
/// not_connected             no store, and no authorization in progress
/// pending                   a link was issued and not yet approved
/// authorized                connected; orders can be fetched
/// reauthorization_required  Shopify withdrew access; connect again
/// ```
pub async fn status(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Query(params): Query<StatusParams>,
) -> Result<Json<Value>, ApiError> {
    let stores = shopify_cred::Entity::find()
        .filter(shopify_cred::Column::OrgId.eq(&user.org_id))
        .filter(shopify_cred::Column::IsActive.eq(true))
        .order_by_asc(shopify_cred::Column::Id)
        .all(&state.db)
        .await?;
    let pending = shopify_oauth_state::Entity::find()
        .filter(shopify_oauth_state::Column::OrgId.eq(&user.org_id))
        .filter(shopify_oauth_state::Column::ExpiresAt.gt(Utc::now()))
        .order_by_desc(shopify_oauth_state::Column::CreatedAt)
        .all(&state.db)
        .await?;

    let wanted = params.shop.as_deref().map(seller_label);
    let chosen = match &wanted {
        Some(wanted) => stores
            .iter()
            .find(|store| seller_label(&store.shop_domain) == *wanted),
        None if stores.len() == 1 => stores.first(),
        None => None,
    };
    let pending_shop = pending
        .iter()
        .find(|p| {
            wanted
                .as_ref()
                .is_none_or(|w| seller_label(&p.shop_domain) == *w)
        })
        .map(|p| p.shop_domain.clone());

    let listed: Vec<Value> = stores.iter().map(describe).collect();
    let mut answer = match chosen {
        Some(store) => {
            let mut one = describe(store);
            // The scopes the store grants now (a new app version's appear
            // once the store accepts it), not only those on record.
            if one["status"] == "authorized" {
                let tenant = Tenant {
                    org_id: user.org_id.clone(),
                    user_id: user.user_id.clone(),
                    seller: Some(store.shop_domain.clone()),
                };
                match shopify::refresh_scopes(&state, &tenant).await {
                    Ok(Some(scopes)) => one["scopes"] = json!(scopes),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!("shopify status: could not read the current scopes: {error:?}");
                    }
                }
            }
            // A new authorization was started but not finished.
            one["pending_shop"] = json!(pending_shop);
            one
        }
        None if !stores.is_empty() && wanted.is_none() => json!({
            "status": "several",
            "message": "this organization has several stores; ask with ?shop= for one",
        }),
        None => json!({
            "status": if pending_shop.is_some() { "pending" } else { "not_connected" },
            "shop": pending_shop,
        }),
    };
    answer["user_id"] = json!(user.user_id);
    answer["org_id"] = json!(user.org_id);
    answer["stores"] = json!(listed);
    Ok(Json(answer))
}

fn describe(store: &shopify_cred::Model) -> Value {
    // A refresh token past its expiry can no longer be used.
    let status = if store.auth_status == "authorized"
        && store.refresh_token_enc.is_some()
        && store
            .refresh_token_expires_at
            .is_some_and(|at| at <= Utc::now())
    {
        "reauthorization_required"
    } else {
        store.auth_status.as_str()
    };
    let method = if store.refresh_token_enc.is_some() {
        "oauth"
    } else if store.client_id.is_some() {
        "client_credentials"
    } else {
        "permanent_token"
    };
    let time =
        |at: Option<DateTime<Utc>>| at.map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true));
    json!({
        "status": status,
        "shop": store.shop_domain,
        "seller_id": seller_label(&store.shop_domain),
        "method": method,
        // true: connected to the built-in mock Shopify, not the real one.
        "mock": store.is_mock,
        "scopes": store.scopes,
        "access_token_expires_at": time(store.access_token_expires_at),
        "refresh_token_expires_at": time(store.refresh_token_expires_at),
    })
}

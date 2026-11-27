//! Connecting the caller's Shopify store through OAuth.
//!
//! ```text
//! POST /api/shopify/connect   { "shop": "my-store.myshopify.com" }
//!   -> { "authorize_url": "..." }   the seller opens this link and approves
//!
//! GET  /api/shopify/status
//!   -> { "status": "authorized", "shop": "...", ... }
//! ```

use axum::{Extension, Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;

use crate::{auth::AuthUser, error::ApiError, marketplace::shopify::oauth, state::AppState};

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
    let authorize_url = oauth::begin(&state.db_pool, &state.config, &user.user_id, &shop).await?;

    Ok(Json(json!({
        "user_id": user.user_id,
        "shop": shop,
        "authorize_url": authorize_url,
        "message": "Open authorize_url in a browser within 10 minutes, signed in to Shopify \
                    as the store's owner, and approve the app.",
    })))
}

/// The state of the caller's Shopify connection:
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
) -> Result<Json<Value>, ApiError> {
    let row = sqlx::query(
        r#"SELECT shop_domain, scopes, is_mock,
                  -- A refresh token past its expiry can no longer be used.
                  CASE WHEN auth_status = 'authorized'
                        AND refresh_token_enc IS NOT NULL
                        AND refresh_token_expires_at <= now()
                       THEN 'reauthorization_required'
                       ELSE auth_status END AS auth_status,
                  CASE WHEN refresh_token_enc IS NOT NULL THEN 'oauth'
                       WHEN client_id IS NOT NULL THEN 'client_credentials'
                       ELSE 'permanent_token' END AS method,
                  to_char(access_token_expires_at AT TIME ZONE 'UTC',
                          'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS access_expires,
                  to_char(refresh_token_expires_at AT TIME ZONE 'UTC',
                          'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS refresh_expires
             FROM shopify_cred
            WHERE user_id = $1 AND is_active"#,
    )
    .bind(&user.user_id)
    .fetch_optional(&state.db_pool)
    .await?;

    let pending_shop: Option<String> = sqlx::query_scalar(
        "SELECT shop_domain FROM shopify_oauth_state
          WHERE user_id = $1 AND expires_at > now()
          ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&user.user_id)
    .fetch_optional(&state.db_pool)
    .await?;

    let answer = match row {
        Some(row) => json!({
            "user_id": user.user_id,
            "status": row.try_get::<String, _>("auth_status")?,
            "shop": row.try_get::<String, _>("shop_domain")?,
            "method": row.try_get::<String, _>("method")?,
            // true: connected to the built-in mock Shopify, not the real one.
            "mock": row.try_get::<bool, _>("is_mock")?,
            "scopes": row.try_get::<Option<String>, _>("scopes")?,
            "access_token_expires_at": row.try_get::<Option<String>, _>("access_expires")?,
            "refresh_token_expires_at": row.try_get::<Option<String>, _>("refresh_expires")?,
            // A new authorization was started but not finished.
            "pending_shop": pending_shop,
        }),
        None => json!({
            "user_id": user.user_id,
            "status": if pending_shop.is_some() { "pending" } else { "not_connected" },
            "shop": pending_shop,
        }),
    };
    Ok(Json(answer))
}

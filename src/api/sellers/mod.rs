//! GET /api/sellers: the seller accounts the caller's organization has
//! connected, on every marketplace.
//!
//! ```text
//! { "org_id": "o-01", "sellers": [
//!     { "marketplace": "amazon", "seller_id": "A20Z5SWVBVGY72", "account_id": "a-01", ... },
//!     { "marketplace": "shopify", "seller_id": "4967a2-2", "shop": "4967a2-2.myshopify.com", ... }
//! ] }
//! ```
//!
//! Any `seller_id` listed here can be passed to the order endpoints.

use axum::{Extension, Json, extract::State};
use serde_json::{Value, json};

use crate::{auth::AuthUser, error::ApiError, marketplace, state::AppState};

pub async fn list(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
) -> Result<Json<Value>, ApiError> {
    let sellers = marketplace::sellers(&state, &user.org_id).await?;
    Ok(Json(json!({
        "user_id": user.user_id,
        "org_id": user.org_id,
        "count": sellers.len(),
        "sellers": sellers,
    })))
}

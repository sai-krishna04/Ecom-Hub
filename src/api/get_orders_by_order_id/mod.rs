//! GET /api/orders/{order_id}?marketplace=amazon[&seller_id=A1..]

use axum::{
    Extension, Json,
    extract::{Path, Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    api,
    auth::AuthUser,
    error::ApiError,
    marketplace::{Marketplace, Tenant, summary::View},
    state::AppState,
};

// Optional so that a missing value produces our JSON error instead of axum's
// plain-text rejection.
#[derive(Deserialize)]
pub struct Params {
    marketplace: Option<String>,
    /// summary (default) or full.
    view: Option<String>,
    seller_id: Option<String>,
}

pub async fn handler(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Path(order_id): Path<String>,
    Query(params): Query<Params>,
) -> Result<Json<Value>, ApiError> {
    // 1. Check the request.
    let marketplace = Marketplace::parse(params.marketplace.as_deref())?;
    let view = View::parse(params.view.as_deref())?;
    let order_id = order_id.trim();
    if order_id.is_empty() {
        return Err(ApiError::BadRequest("order_id is required".to_string()));
    }

    // 2. Fetch from the marketplace. Fails if the organization has not
    //    connected it (or that seller).
    let tenant = Tenant {
        org_id: user.org_id.clone(),
        user_id: user.user_id.clone(),
        seller: params.seller_id.filter(|s| !s.trim().is_empty()),
    };
    let lookup = marketplace.order_by_id(&state, &tenant, order_id).await?;

    // 3. Answer. `order` is null if the marketplace has no such order.
    Ok(Json(json!({
        "authorized": true,
        "user_id": user.user_id,
        "org_id": user.org_id,
        "marketplace": marketplace.code(),
        "seller_id": lookup.seller_id,
        "source": api::source(lookup.source),
        "order_id": order_id,
        "found": lookup.order.is_some(),
        "view": api::view_name(view),
        "order": lookup.order.map(|order| view.order(order)),
        "message": api::message(lookup.source),
    })))
}

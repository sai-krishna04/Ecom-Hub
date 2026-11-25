//! GET /api/orders?marketplace=amazon&from_date=2026-11-01&to_date=2026-11-24

use axum::{
    Extension, Json,
    extract::{Query, State},
};
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{api, auth::AuthUser, error::ApiError, marketplace::Marketplace, state::AppState};

/// Longest date range one request may ask for.
const MAX_RANGE_DAYS: i64 = 31;

// Fields are optional so that a missing one produces our JSON error instead
// of axum's plain-text rejection.
#[derive(Deserialize)]
pub struct Params {
    marketplace: Option<String>,
    from_date: Option<String>,
    to_date: Option<String>,
}

pub async fn handler(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Query(params): Query<Params>,
) -> Result<Json<Value>, ApiError> {
    // 1. Check the request.
    let marketplace = Marketplace::parse(params.marketplace.as_deref())?;
    let from_date = parse_date("from_date", params.from_date.as_deref())?;
    let to_date = parse_date("to_date", params.to_date.as_deref())?;
    if from_date > to_date {
        return Err(ApiError::BadRequest(
            "from_date cannot be after to_date".to_string(),
        ));
    }
    if (to_date - from_date).num_days() > MAX_RANGE_DAYS {
        return Err(ApiError::BadRequest(format!(
            "date range cannot exceed {MAX_RANGE_DAYS} days"
        )));
    }

    // 2. Fetch from the marketplace. Fails if the user has not connected it.
    let list = marketplace
        .orders_by_date_range(&state, &user.user_id, from_date, to_date)
        .await?;

    // 3. Answer. The orders are in the marketplace's own format.
    Ok(Json(json!({
        "authorized": true,
        "user_id": user.user_id,
        "marketplace": marketplace.code(),
        "source": api::source(list.source),
        "from_date": from_date.to_string(),
        "to_date": to_date.to_string(),
        "count": list.orders.len(),
        // false: the marketplace had more than we fetch at once; ask for a
        // shorter date range to get the rest.
        "complete": list.complete,
        "orders": list.orders,
        "message": api::message(list.source),
    })))
}

fn parse_date(field: &str, value: Option<&str>) -> Result<NaiveDate, ApiError> {
    value
        .and_then(|value| NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").ok())
        .ok_or_else(|| ApiError::BadRequest(format!("{field} is required as YYYY-MM-DD")))
}

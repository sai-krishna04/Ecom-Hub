//! GET /api/orders?marketplace=amazon&from_date=2026-11-01&to_date=2026-11-24[&seller_id=A1..]
//!
//! `seller_id` names the seller account (for Shopify the store's name or
//! domain); needed only when the organization has more than one on that
//! marketplace.

use axum::{
    Extension, Json,
    extract::{Query, State},
};
use chrono::NaiveDate;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    api,
    auth::AuthUser,
    error::ApiError,
    marketplace::{Marketplace, Tenant, summary::View},
    state::AppState,
};

/// Most days one request may ask for, counting both ends.
const MAX_RANGE_DAYS: i64 = 60;

// Fields are optional so that a missing one produces our JSON error instead
// of axum's plain-text rejection.
#[derive(Deserialize)]
pub struct Params {
    marketplace: Option<String>,
    from_date: Option<String>,
    to_date: Option<String>,
    /// summary (default) or full.
    view: Option<String>,
    seller_id: Option<String>,
}

pub async fn handler(
    State(state): State<AppState>,
    Extension(user): Extension<AuthUser>,
    Query(params): Query<Params>,
) -> Result<Json<Value>, ApiError> {
    // 1. Check the request.
    let marketplace = Marketplace::parse(params.marketplace.as_deref())?;
    let view = View::parse(params.view.as_deref())?;
    let from_date = parse_date("from_date", params.from_date.as_deref())?;
    let to_date = parse_date("to_date", params.to_date.as_deref())?;
    if from_date > to_date {
        return Err(ApiError::BadRequest(
            "from_date cannot be after to_date".to_string(),
        ));
    }
    // Both days count: 2026-11-01 to 2026-12-30 is 60 days.
    if (to_date - from_date).num_days() + 1 > MAX_RANGE_DAYS {
        return Err(ApiError::BadRequest(format!(
            "date range cannot exceed {MAX_RANGE_DAYS} days"
        )));
    }

    // 2. Fetch from the marketplace. Fails if the organization has not
    //    connected it (or that seller).
    let tenant = Tenant {
        org_id: user.org_id.clone(),
        user_id: user.user_id.clone(),
        seller: params.seller_id.filter(|s| !s.trim().is_empty()),
    };
    let list = marketplace
        .orders_by_date_range(&state, &tenant, from_date, to_date)
        .await?;

    // 3. Answer, in the view asked for (the short format by default).
    Ok(Json(json!({
        "authorized": true,
        "user_id": user.user_id,
        "org_id": user.org_id,
        "marketplace": marketplace.code(),
        "seller_id": list.seller_id,
        "source": api::source(list.source),
        "from_date": from_date.to_string(),
        "to_date": to_date.to_string(),
        "count": list.orders.len(),
        // false: the marketplace had more than we fetch at once; ask for a
        // shorter date range to get the rest.
        "complete": list.complete,
        // What could not be had (invoices, returns...), if anything.
        "warnings": list.warnings,
        "view": api::view_name(view),
        "orders": list.orders.into_iter().map(|order| view.order(order)).collect::<Vec<_>>(),
        "message": api::message(list.source),
    })))
}

fn parse_date(field: &str, value: Option<&str>) -> Result<NaiveDate, ApiError> {
    value
        .and_then(|value| NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d").ok())
        .ok_or_else(|| ApiError::BadRequest(format!("{field} is required as YYYY-MM-DD")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_must_be_written_as_year_month_day() {
        assert!(parse_date("from_date", Some("2026-11-01")).is_ok());
        assert!(parse_date("from_date", Some(" 2026-11-01 ")).is_ok());
        assert!(parse_date("from_date", Some("01-11-2026")).is_err());
        assert!(parse_date("from_date", None).is_err());
    }
}

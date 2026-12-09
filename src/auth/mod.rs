//! Authentication of requests coming from the Frappe app.
//!
//! Every request under `/api` must carry:
//!
//! ```text
//! X-User-Id: u-01
//! Authorization: Bearer <secret>
//! ```
//!
//! Only the SHA-256 hash of a secret is stored (table `credentials`), so the
//! presented secret is hashed and compared with the user's one active hash.

use axum::{
    extract::{Request, State},
    http::{HeaderMap, header::AUTHORIZATION},
    middleware::Next,
    response::Response,
};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter,
    QuerySelect, TransactionTrait, sea_query::Expr,
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{
    entities::{credentials, organizations, users},
    error::ApiError,
    state::AppState,
};

/// The caller, once verified. Handlers read it with `Extension<AuthUser>`.
#[derive(Clone, Debug)]
pub struct AuthUser {
    pub user_id: String,
    /// The caller's organization: the only seller accounts it can reach.
    pub org_id: String,
}

fn hash_secret(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

fn header(headers: &HeaderMap, name: impl axum::http::header::AsHeaderName) -> Option<&str> {
    headers
        .get(name)?
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Middleware: lets the request through only if the user ID and secret match
/// an active credential of an active user in an active organization.
pub async fn require_auth(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let headers = request.headers();
    let user_id = header(headers, "x-user-id")
        .ok_or(ApiError::Unauthorized)?
        .to_string();
    let secret = header(headers, AUTHORIZATION)
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|secret| !secret.is_empty())
        .ok_or(ApiError::Unauthorized)?;
    let presented = hash_secret(secret);

    let stored = active_secret(&state.db, &user_id).await?;

    // Compare in constant time, and compare even when the user is unknown, so
    // response time does not reveal which user IDs exist.
    let found = stored.is_some();
    let (stored_hash, org_id) =
        stored.unwrap_or_else(|| (vec![0u8; presented.len()], String::new()));
    let matches: bool = stored_hash.ct_eq(&presented).into();
    if !(found && matches) {
        tracing::warn!("rejected request: bad credentials");
        return Err(ApiError::Unauthorized);
    }

    request
        .extensions_mut()
        .insert(AuthUser { user_id, org_id });
    Ok(next.run(request).await)
}

/// The user's one active secret hash and organization, if the user and the
/// organization are both active.
async fn active_secret(
    db: &DatabaseConnection,
    user_id: &str,
) -> Result<Option<(Vec<u8>, String)>, ApiError> {
    let found = credentials::Entity::find()
        .select_only()
        .column(credentials::Column::SecretHash)
        .column(credentials::Column::OrgId)
        .filter(credentials::Column::UserId.eq(user_id))
        .filter(credentials::Column::IsActive.eq(true))
        .filter(Expr::cust_with_values(
            "EXISTS (SELECT 1 FROM users u JOIN organizations o ON o.id = u.org_id
                      WHERE u.id = credentials.user_id AND u.org_id = credentials.org_id
                        AND u.is_active AND o.is_active)",
            Vec::<sea_orm::Value>::new(),
        ))
        .into_tuple::<(Vec<u8>, String)>()
        .one(db)
        .await?;
    Ok(found)
}

/// A freshly issued secret. The plaintext exists only here; show it once.
pub struct IssuedSecret {
    pub user_id: String,
    pub org_id: String,
    pub secret: String,
    pub user_created: bool,
    pub org_created: bool,
}

/// Issue a new API secret for the user with this email, creating the user if
/// needed. A new user joins `org` (created if no organization has that
/// name), or a new organization of their own. Any previous secret of that
/// user is deactivated in the same transaction, so exactly one secret is
/// active afterwards.
pub async fn issue_secret(
    db: &DatabaseConnection,
    email: &str,
    name: Option<&str>,
    org: Option<&str>,
) -> Result<IssuedSecret, Box<dyn std::error::Error>> {
    let tx = db.begin().await?;

    let existing = users::Entity::find()
        .filter(Expr::cust_with_values("lower(email) = lower($1)", [email]))
        .one(&tx)
        .await?;
    let user_created = existing.is_none();
    let mut org_created = false;
    let user = match existing {
        Some(user) => {
            if let Some(org) = org {
                let named = find_org(&tx, org).await?;
                if named.as_ref().map(|o| &o.id) != Some(&user.org_id) {
                    return Err(format!(
                        "{email} already belongs to organization {}; it cannot be moved by \
                         issue-secret",
                        user.org_id
                    )
                    .into());
                }
            }
            user
        }
        None => {
            let name = name.ok_or("no user has this email; pass a name to create one")?;
            let org_name = org.map_or_else(
                || format!("{name} <{}>", email.to_lowercase()),
                str::to_string,
            );
            let org_id = match find_org(&tx, &org_name).await? {
                Some(found) => found.id,
                None => {
                    org_created = true;
                    organizations::ActiveModel {
                        name: Set(org_name),
                        ..Default::default()
                    }
                    .insert(&tx)
                    .await?
                    .id
                }
            };
            users::ActiveModel {
                name: Set(name.to_string()),
                email: Set(email.to_string()),
                org_id: Set(org_id),
                ..Default::default()
            }
            .insert(&tx)
            .await?
        }
    };

    // 32 random bytes from the operating system, shown as 64 hex characters.
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| format!("could not get random bytes: {err}"))?;
    let secret = hex::encode(bytes);

    credentials::Entity::update_many()
        .col_expr(credentials::Column::IsActive, Expr::value(false))
        .filter(credentials::Column::UserId.eq(&user.id))
        .filter(credentials::Column::IsActive.eq(true))
        .exec(&tx)
        .await?;
    credentials::ActiveModel {
        user_id: Set(user.id.clone()),
        org_id: Set(user.org_id.clone()),
        secret_hash: Set(hash_secret(&secret)),
        ..Default::default()
    }
    .insert(&tx)
    .await?;

    tx.commit().await?;
    Ok(IssuedSecret {
        user_id: user.id,
        org_id: user.org_id,
        secret,
        user_created,
        org_created,
    })
}

async fn find_org(
    db: &impl sea_orm::ConnectionTrait,
    name: &str,
) -> Result<Option<organizations::Model>, sea_orm::DbErr> {
    organizations::Entity::find()
        .filter(Expr::cust_with_values(
            "lower(name) = lower($1)",
            [name.trim()],
        ))
        .one(db)
        .await
}

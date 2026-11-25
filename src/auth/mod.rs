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
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use subtle::ConstantTimeEq;

use crate::{error::ApiError, state::AppState};

/// The caller, once verified. Handlers read it with `Extension<AuthUser>`.
#[derive(Clone)]
pub struct AuthUser {
    pub user_id: String,
}

fn hash_secret(secret: &str) -> Vec<u8> {
    Sha256::digest(secret.as_bytes()).to_vec()
}

fn header<'a>(
    headers: &'a HeaderMap,
    name: impl axum::http::header::AsHeaderName,
) -> Option<&'a str> {
    headers
        .get(name)?
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Middleware: lets the request through only if the user ID and secret match
/// an active credential of an active user.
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

    let stored: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT c.secret_hash
           FROM credentials c
           JOIN users u ON u.id = c.user_id
          WHERE c.user_id = $1 AND c.is_active AND u.is_active",
    )
    .bind(&user_id)
    .fetch_optional(&state.db_pool)
    .await?;

    // Compare in constant time, and compare even when the user is unknown, so
    // response time does not reveal which user IDs exist.
    let found = stored.is_some();
    let stored = stored.unwrap_or_else(|| vec![0u8; presented.len()]);
    let matches: bool = stored.ct_eq(&presented).into();
    if !(found && matches) {
        tracing::warn!("rejected request: bad credentials");
        return Err(ApiError::Unauthorized);
    }

    request.extensions_mut().insert(AuthUser { user_id });
    Ok(next.run(request).await)
}

/// A freshly issued secret. The plaintext exists only here; show it once.
pub struct IssuedSecret {
    pub user_id: String,
    pub secret: String,
    pub user_created: bool,
}

/// Issue a new API secret for the user with this email, creating the user if
/// needed. Any previous secret of that user is deactivated in the same
/// transaction, so exactly one secret is active afterwards.
pub async fn issue_secret(
    pool: &PgPool,
    email: &str,
    name: Option<&str>,
) -> Result<IssuedSecret, Box<dyn std::error::Error>> {
    let mut tx = pool.begin().await?;

    let existing: Option<String> =
        sqlx::query_scalar("SELECT id FROM users WHERE lower(email) = lower($1)")
            .bind(email)
            .fetch_optional(&mut *tx)
            .await?;
    let user_created = existing.is_none();
    let user_id: String = match existing {
        Some(id) => id,
        None => {
            let name = name.ok_or("no user has this email; pass a name to create one")?;
            sqlx::query_scalar("INSERT INTO users (name, email) VALUES ($1, $2) RETURNING id")
                .bind(name)
                .bind(email)
                .fetch_one(&mut *tx)
                .await?
        }
    };

    // 32 random bytes from the operating system, shown as 64 hex characters.
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| format!("could not get random bytes: {err}"))?;
    let secret = hex::encode(bytes);

    sqlx::query("UPDATE credentials SET is_active = false WHERE user_id = $1 AND is_active")
        .bind(&user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO credentials (user_id, secret_hash) VALUES ($1, $2)")
        .bind(&user_id)
        .bind(hash_secret(&secret))
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(IssuedSecret {
        user_id,
        secret,
        user_created,
    })
}

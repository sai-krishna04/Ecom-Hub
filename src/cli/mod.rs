//! Commands run from the terminal instead of starting the server.
//!
//! ```text
//! marketplace-middleware migrate [--check | --force]
//!     Bring the database in line with the models (see `schema`).
//!
//! marketplace-middleware issue-secret <email> [name]
//!     Create the user if needed and issue a new API secret for Frappe.
//!
//! marketplace-middleware connect <amazon|flipkart|shopify> <email>
//!     Ask for that marketplace's credentials and store them, encrypted.
//!     Running it again replaces the stored credentials.
//!
//! marketplace-middleware disconnect <amazon|flipkart|shopify> <email>
//!     Delete that marketplace's stored credentials.
//!
//! marketplace-middleware shopify-authorize <email> <shop>
//!     Print the Shopify link where the seller approves our Shopify app
//!     (OAuth). The server must be running to receive Shopify's answer.
//!
//! marketplace-middleware fetch-orders <amazon|flipkart|shopify> <email> <from> <to>
//! marketplace-middleware fetch-order  <amazon|flipkart|shopify> <email> <order-id>
//!     Fetch a user's orders exactly as the API would and print the answer.
//!     For checking a connection without the user's API secret.
//! ```
//!
//! Credentials are typed at a prompt, not passed as arguments, so they do not
//! end up in the shell history.

use std::{
    io::{self, BufRead, Write},
    sync::Arc,
};

use chrono::NaiveDate;
use serde_json::json;
use sqlx::PgPool;

use crate::{
    auth,
    config::AppConfig,
    crypto, database,
    marketplace::{Marketplace, shopify},
    schema,
    state::AppState,
};

type CommandResult = Result<(), Box<dyn std::error::Error>>;

/// Run the command named by the arguments. Returns `false` if the arguments
/// name no command, meaning the server should start as usual.
pub async fn run(config: &Arc<AppConfig>, args: &[String]) -> bool {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["migrate"] => migrate(config, schema::Mode::Apply, false).await,
        ["migrate", "--check"] => migrate(config, schema::Mode::Check, false).await,
        ["migrate", "--force"] => migrate(config, schema::Mode::Apply, true).await,
        ["issue-secret", email] => issue_secret(config, email, None).await,
        ["issue-secret", email, name] => issue_secret(config, email, Some(name)).await,
        ["connect", marketplace, email] => connect(config, marketplace, email).await,
        ["disconnect", marketplace, email] => disconnect(config, marketplace, email).await,
        ["shopify-authorize", email, shop] => shopify_authorize(config, email, shop).await,
        ["fetch-orders", marketplace, email, from, to] => {
            fetch(config, marketplace, email, Fetch::Range(from, to)).await
        }
        ["fetch-order", marketplace, email, order_id] => {
            fetch(config, marketplace, email, Fetch::One(order_id)).await
        }
        [] => return false,
        _ => Err("unknown command. Usage:\n  \
                  migrate [--check | --force]\n  \
                  issue-secret <email> [name]\n  \
                  connect <amazon|flipkart|shopify> <email>\n  \
                  disconnect <amazon|flipkart|shopify> <email>\n  \
                  shopify-authorize <email> <shop>\n  \
                  fetch-orders <amazon|flipkart|shopify> <email> <from> <to>\n  \
                  fetch-order <amazon|flipkart|shopify> <email> <order-id>"
            .into()),
    };

    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
    true
}

// ---------------------------------------------------------------------------
// migrate
// ---------------------------------------------------------------------------

async fn migrate(config: &AppConfig, mode: schema::Mode, force: bool) -> CommandResult {
    let pool = database::connect(&config.database_url).await?;
    let report = schema::migrate(&pool, mode, force)
        .await
        .map_err(|err| err.to_string())?;

    let check = mode == schema::Mode::Check;
    for (model, before, after) in &report.synced {
        let before = before.as_deref().unwrap_or("new");
        let verb = if check { "would sync" } else { "synced" };
        eprintln!("{verb} {model}: {before} -> {after}");
    }
    for statement in &report.statements {
        let first_line = statement.lines().next().unwrap_or_default();
        eprintln!("    {first_line}");
    }
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }

    match (report.is_empty(), check) {
        (true, _) => eprintln!("the database matches the models"),
        (false, true) => {
            eprintln!("nothing was changed (--check); run migrate to apply");
            std::process::exit(1);
        }
        (false, false) => eprintln!("the database now matches the models"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// issue-secret
// ---------------------------------------------------------------------------

/// Issue a new API secret and print it once. Only its hash is stored.
async fn issue_secret(config: &AppConfig, email: &str, name: Option<&str>) -> CommandResult {
    let pool = database::connect(&config.database_url).await?;
    let issued = auth::issue_secret(&pool, email, name).await?;

    if issued.user_created {
        eprintln!("created user {}", issued.user_id);
    }
    eprintln!("previous secret (if any) is now inactive; store this one, it is not shown again");
    println!("user_id={}", issued.user_id);
    println!("secret={}", issued.secret);
    Ok(())
}

// ---------------------------------------------------------------------------
// connect / disconnect
// ---------------------------------------------------------------------------

async fn connect(config: &AppConfig, marketplace: &str, email: &str) -> CommandResult {
    let pool = database::connect(&config.database_url).await?;
    let user_id = find_user(&pool, email).await?;
    let key = &config.credential_key;

    let credential_id = match marketplace {
        "amazon" => connect_amazon(&pool, key, &user_id).await?,
        "flipkart" => connect_flipkart(&pool, key, &user_id).await?,
        "shopify" => connect_shopify(&pool, key, &user_id, config.shopify_mock).await?,
        _ => return Err("marketplace must be amazon, flipkart or shopify".into()),
    };

    eprintln!("{marketplace} is connected for {user_id} (credential {credential_id})");
    Ok(())
}

async fn disconnect(config: &AppConfig, marketplace: &str, email: &str) -> CommandResult {
    let delete = match marketplace {
        "amazon" => "DELETE FROM amazon_cred WHERE user_id = $1",
        "flipkart" => "DELETE FROM flipkart_cred WHERE user_id = $1",
        "shopify" => "DELETE FROM shopify_cred WHERE user_id = $1",
        _ => return Err("marketplace must be amazon, flipkart or shopify".into()),
    };
    let pool = database::connect(&config.database_url).await?;
    let user_id = find_user(&pool, email).await?;
    let deleted = sqlx::query(delete)
        .bind(&user_id)
        .execute(&pool)
        .await?
        .rows_affected();

    if deleted == 0 {
        eprintln!("{marketplace} was not connected for {user_id}");
    } else {
        eprintln!("{marketplace} is disconnected for {user_id}");
    }
    Ok(())
}

/// Shopify through OAuth: print the link where the seller approves the app.
async fn shopify_authorize(config: &AppConfig, email: &str, shop: &str) -> CommandResult {
    let pool = database::connect(&config.database_url).await?;
    let user_id = find_user(&pool, email).await?;
    let url = shopify::oauth::begin(&pool, config, &user_id, shop)
        .await
        .map_err(|err| err.parts().1)?;

    eprintln!("open this link within 10 minutes, signed in to Shopify as the store's owner:");
    println!("{url}");
    Ok(())
}

/// Amazon: the seller's SP-API app credentials and refresh token.
async fn connect_amazon(
    pool: &PgPool,
    key: &[u8; 32],
    user_id: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let seller_id = ask("Seller ID (merchant token)", None)?;
    let region = ask("Region: na, eu or fe (India is eu)", Some("eu"))?;
    let marketplace_ids = ask(
        "Marketplace IDs, comma-separated (India is A21TJRUUN4KGV)",
        Some("A21TJRUUN4KGV"),
    )?;
    let client_id = ask("LWA client ID", None)?;
    let client_secret = ask_secret("LWA client secret")?;
    let refresh_token = ask_secret("Refresh token")?;

    let marketplace_ids: Vec<String> = marketplace_ids
        .split(',')
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();

    // Reconnecting replaces the credentials and drops the old access token.
    let id = sqlx::query_scalar(
        "INSERT INTO amazon_cred
                (user_id, seller_id, region, amazon_marketplace_ids,
                 client_id, client_secret_enc, refresh_token_enc)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (user_id, marketplace_id) DO UPDATE
            SET seller_id = EXCLUDED.seller_id,
                region = EXCLUDED.region,
                amazon_marketplace_ids = EXCLUDED.amazon_marketplace_ids,
                client_id = EXCLUDED.client_id,
                client_secret_enc = EXCLUDED.client_secret_enc,
                refresh_token_enc = EXCLUDED.refresh_token_enc,
                access_token_enc = NULL,
                access_token_expires_at = NULL,
                is_active = true
         RETURNING id",
    )
    .bind(user_id)
    .bind(seller_id)
    .bind(region)
    .bind(marketplace_ids)
    .bind(client_id)
    .bind(encrypt(key, &client_secret)?)
    .bind(encrypt(key, &refresh_token)?)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Flipkart: the seller's API application ID and secret.
async fn connect_flipkart(
    pool: &PgPool,
    key: &[u8; 32],
    user_id: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let app_id = ask("Application ID", None)?;
    let app_secret = ask_secret("Application secret")?;
    // The seller ID only labels the account here; the Flipkart API never
    // needs it. If the seller does not have one to hand, the application ID
    // identifies the account just as well.
    let seller_id = ask(
        "Seller ID (press Enter to use the Application ID)",
        Some(""),
    )?;
    let seller_id = if seller_id.is_empty() {
        app_id.clone()
    } else {
        seller_id
    };

    let id = sqlx::query_scalar(
        "INSERT INTO flipkart_cred (user_id, seller_id, app_id, app_secret_enc)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (user_id, marketplace_id) DO UPDATE
            SET seller_id = EXCLUDED.seller_id,
                app_id = EXCLUDED.app_id,
                app_secret_enc = EXCLUDED.app_secret_enc,
                access_token_enc = NULL,
                access_token_expires_at = NULL,
                is_active = true
         RETURNING id",
    )
    .bind(user_id)
    .bind(seller_id)
    .bind(app_id)
    .bind(encrypt(key, &app_secret)?)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Shopify without OAuth: either a permanent Admin API token (legacy custom
/// app) or the client ID and secret of the seller's own Dev Dashboard app.
/// To authorize our Shopify app instead, see `shopify_authorize`.
async fn connect_shopify(
    pool: &PgPool,
    key: &[u8; 32],
    user_id: &str,
    mock: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    // Accepts "my-store", "my-store.myshopify.com" or the full https:// address,
    // and refuses anything else before the database does.
    let shop_domain = ask("Shop domain (for example my-store.myshopify.com)", None)?;
    let shop_domain = shopify::oauth::normalize_shop(&shop_domain).map_err(|_| {
        format!(
            "\"{shop_domain}\" is not a Shopify domain. Use the store's myshopify.com address \
             (Shopify admin > Settings > Domains), for example my-store.myshopify.com, \
             not its custom domain"
        )
    })?;
    let access_token = ask(
        "Admin API access token (shpat_...). Leave empty to use a client ID and secret",
        Some(""),
    )?;

    // In mock mode, never replace a real connection with a mock one.
    if mock {
        let real: Option<bool> =
            sqlx::query_scalar("SELECT true FROM shopify_cred WHERE user_id = $1 AND NOT is_mock")
                .bind(user_id)
                .fetch_optional(pool)
                .await?;
        if real.is_some() {
            return Err(
                "this user already has a real Shopify connection, and SHOPIFY_MOCK is \
                        on: turn SHOPIFY_MOCK off to replace it (nothing was changed)"
                    .into(),
            );
        }
    }

    // Exactly one of the two ways is stored; the other columns stay empty.
    let (access_token_enc, client_id, client_secret_enc) = if access_token.is_empty() {
        let client_id = ask("Client ID", None)?;
        let client_secret = ask_secret("Client secret")?;
        (None, Some(client_id), Some(encrypt(key, &client_secret)?))
    } else {
        (Some(encrypt(key, &access_token)?), None, None)
    };

    let id = sqlx::query_scalar(
        "INSERT INTO shopify_cred
                (user_id, shop_domain, access_token_enc, client_id, client_secret_enc, is_mock)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (user_id, marketplace_id) DO UPDATE
            SET shop_domain = EXCLUDED.shop_domain,
                access_token_enc = EXCLUDED.access_token_enc,
                client_id = EXCLUDED.client_id,
                client_secret_enc = EXCLUDED.client_secret_enc,
                access_token_expires_at = NULL,
                refresh_token_enc = NULL,
                refresh_token_expires_at = NULL,
                scopes = NULL,
                auth_status = 'authorized',
                is_mock = EXCLUDED.is_mock,
                is_active = true
         RETURNING id",
    )
    .bind(user_id)
    .bind(shop_domain)
    .bind(access_token_enc)
    .bind(client_id)
    .bind(client_secret_enc)
    .bind(mock)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

// ---------------------------------------------------------------------------
// fetch-orders / fetch-order
// ---------------------------------------------------------------------------

enum Fetch<'a> {
    /// From and to dates, as YYYY-MM-DD.
    Range(&'a str, &'a str),
    One(&'a str),
}

/// Fetch through the same code as the API handlers and print the result.
async fn fetch(
    config: &Arc<AppConfig>,
    marketplace: &str,
    email: &str,
    what: Fetch<'_>,
) -> CommandResult {
    // Show the log lines the server would print, apart from the answer.
    tracing_subscriber::fmt().with_writer(io::stderr).init();

    let marketplace = Marketplace::parse(Some(marketplace)).map_err(|err| err.parts().1)?;
    let pool = database::connect(&config.database_url).await?;
    let user_id = find_user(&pool, email).await?;
    if config.marketplace_log_days > 0 {
        crate::marketplace::request_log::enable(pool.clone());
    }
    let state = AppState {
        config: config.clone(),
        http_client: crate::marketplace::http::client()?,
        db_pool: pool,
    };

    let answer = match what {
        Fetch::Range(from, to) => {
            let date = |text: &str| {
                NaiveDate::parse_from_str(text, "%Y-%m-%d")
                    .map_err(|_| format!("{text} is not a date written as YYYY-MM-DD"))
            };
            let list = marketplace
                .orders_by_date_range(&state, &user_id, date(from)?, date(to)?)
                .await
                .map_err(|err| err.parts().1)?;
            json!({
                "count": list.orders.len(),
                "complete": list.complete,
                "orders": list.orders,
            })
        }
        Fetch::One(order_id) => {
            let lookup = marketplace
                .order_by_id(&state, &user_id, order_id)
                .await
                .map_err(|err| err.parts().1)?;
            json!({ "found": lookup.order.is_some(), "order": lookup.order })
        }
    };
    println!("{}", serde_json::to_string_pretty(&answer)?);
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The ID of the active user with this email.
async fn find_user(pool: &PgPool, email: &str) -> Result<String, Box<dyn std::error::Error>> {
    let user_id: Option<String> =
        sqlx::query_scalar("SELECT id FROM users WHERE lower(email) = lower($1) AND is_active")
            .bind(email)
            .fetch_optional(pool)
            .await?;
    user_id.ok_or_else(|| {
        format!("no active user has the email {email}; run issue-secret first").into()
    })
}

/// Ask one question on the terminal. An empty answer takes the default; with
/// no default, an answer is required.
fn ask(question: &str, default: Option<&str>) -> Result<String, Box<dyn std::error::Error>> {
    match default {
        Some(default) if !default.is_empty() => eprint!("{question} [{default}]: "),
        _ => eprint!("{question}: "),
    }
    io::stderr().flush()?;

    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    let answer = answer.trim();

    match (answer.is_empty(), default) {
        (false, _) => Ok(answer.to_string()),
        (true, Some(default)) => Ok(default.to_string()),
        (true, None) => Err(format!("\"{question}\" is required").into()),
    }
}

/// Like `ask`, but what is typed is not shown (nor left in the terminal's
/// scrollback). Typing is hidden with `stty` while a terminal is attached;
/// piped input is read as it is.
fn ask_secret(question: &str) -> Result<String, Box<dyn std::error::Error>> {
    use std::io::IsTerminal;
    use std::process::{Command, Stdio};

    let terminal = io::stdin().is_terminal();
    let stty = |arg: &str| {
        Command::new("stty")
            .arg(arg)
            .stdin(Stdio::inherit())
            .status()
            .is_ok_and(|status| status.success())
    };
    let hidden = terminal && stty("-echo");
    let answer = ask(&format!("{question} (hidden)"), None);
    if hidden {
        stty("echo");
        eprintln!();
    }
    answer
}

fn encrypt(key: &[u8; 32], secret: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    crypto::encrypt(key, secret).map_err(|_| "could not encrypt the credential".into())
}

//! Commands run from the terminal instead of starting the server.
//!
//! ```text
//! marketplace-middleware issue-secret <email> [name]
//!     Create the user if needed and issue a new API secret for Frappe.
//!
//! marketplace-middleware connect <amazon|flipkart|shopify> <email>
//!     Ask for that marketplace's credentials and store them, encrypted.
//!     Running it again replaces the stored credentials.
//!
//! marketplace-middleware disconnect <amazon|flipkart|shopify> <email>
//!     Delete that marketplace's stored credentials.
//! ```
//!
//! Credentials are typed at a prompt, not passed as arguments, so they do not
//! end up in the shell history.

use std::io::{self, BufRead, Write};

use sqlx::PgPool;

use crate::{auth, config::AppConfig, crypto, database};

type CommandResult = Result<(), Box<dyn std::error::Error>>;

/// Run the command named by the arguments. Returns `false` if the arguments
/// name no command, meaning the server should start as usual.
pub async fn run(config: &AppConfig, args: &[String]) -> bool {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["issue-secret", email] => issue_secret(config, email, None).await,
        ["issue-secret", email, name] => issue_secret(config, email, Some(name)).await,
        ["connect", marketplace, email] => connect(config, marketplace, email).await,
        ["disconnect", marketplace, email] => disconnect(config, marketplace, email).await,
        [] => return false,
        _ => Err("unknown command. Usage:\n  \
                  issue-secret <email> [name]\n  \
                  connect <amazon|flipkart|shopify> <email>\n  \
                  disconnect <amazon|flipkart|shopify> <email>"
            .into()),
    };

    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
    true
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
        "shopify" => connect_shopify(&pool, key, &user_id).await?,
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
    let client_secret = ask("LWA client secret", None)?;
    let refresh_token = ask("Refresh token", None)?;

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
    let app_secret = ask("Application secret", None)?;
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

/// Shopify: either a permanent Admin API token (legacy custom app) or the
/// client ID and secret of a Dev Dashboard app.
async fn connect_shopify(
    pool: &PgPool,
    key: &[u8; 32],
    user_id: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let shop_domain = ask("Shop domain (for example my-store.myshopify.com)", None)?.to_lowercase();
    let access_token = ask(
        "Admin API access token (shpat_...). Leave empty to use a client ID and secret",
        Some(""),
    )?;

    // Exactly one of the two ways is stored; the other columns stay empty.
    let (access_token_enc, client_id, client_secret_enc) = if access_token.is_empty() {
        let client_id = ask("Client ID", None)?;
        let client_secret = ask("Client secret", None)?;
        (None, Some(client_id), Some(encrypt(key, &client_secret)?))
    } else {
        (Some(encrypt(key, &access_token)?), None, None)
    };

    let id = sqlx::query_scalar(
        "INSERT INTO shopify_cred
                (user_id, shop_domain, access_token_enc, client_id, client_secret_enc)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (user_id, marketplace_id) DO UPDATE
            SET shop_domain = EXCLUDED.shop_domain,
                access_token_enc = EXCLUDED.access_token_enc,
                client_id = EXCLUDED.client_id,
                client_secret_enc = EXCLUDED.client_secret_enc,
                access_token_expires_at = NULL,
                is_active = true
         RETURNING id",
    )
    .bind(user_id)
    .bind(shop_domain)
    .bind(access_token_enc)
    .bind(client_id)
    .bind(client_secret_enc)
    .fetch_one(pool)
    .await?;
    Ok(id)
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

fn encrypt(key: &[u8; 32], secret: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    crypto::encrypt(key, secret).map_err(|_| "could not encrypt the credential".into())
}

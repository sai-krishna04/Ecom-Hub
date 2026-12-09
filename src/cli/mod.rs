//! Commands run from the terminal instead of starting the server.
//!
//! ```text
//! marketplace-middleware help
//!
//! marketplace-middleware check
//!     Check the configuration (and, with APP_ENV=production, that nothing
//!     meant for development is on), the database connection and whether
//!     migrations are pending. Exits non-zero on any problem; for deploys.
//!
//! marketplace-middleware migrate [--check]
//!     Apply new migrations (migrations/) and reseal stored secrets (see
//!     `database`). --check only lists what would run.
//!
//! marketplace-middleware issue-secret <email> [name] [--org <organization>]
//!     Create the user if needed and issue a new API secret for Frappe. A new
//!     user joins --org (created if no organization has that name), or an
//!     organization of their own.
//!
//! marketplace-middleware connect <amazon|flipkart|shopify> <email>
//!     Ask for a seller account's credentials and store them, sealed, for the
//!     user's organization. Connecting the same seller again replaces them;
//!     another seller is added beside the first.
//!
//! marketplace-middleware disconnect <amazon|flipkart|shopify> <email> [seller]
//!     Delete a seller account (named if the organization has several).
//!
//! marketplace-middleware sellers <email>
//!     List the seller accounts of the user's organization.
//!
//! marketplace-middleware shopify-authorize <email> <shop>
//!     Print the Shopify link where the seller approves our Shopify app
//!     (OAuth). The server must be running to receive Shopify's answer.
//!
//! marketplace-middleware fetch-orders <amazon|flipkart|shopify> <email> <from> <to> [seller]
//! marketplace-middleware fetch-order  <amazon|flipkart|shopify> <email> <order-id> [seller]
//!     Fetch orders exactly as the API would and print the answer. For
//!     checking a connection without the user's API secret.
//! ```
//!
//! Credentials are typed at a prompt (secrets hidden), not passed as
//! arguments, so they end up neither in the shell history nor on screen.

use std::{
    io::{self, BufRead, Write},
    sync::Arc,
};

use chrono::NaiveDate;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    EntityTrait, QueryFilter, TransactionTrait, sea_query::Expr,
};
use serde_json::json;

use crate::{
    auth,
    config::AppConfig,
    crypto::{Aad, Keyring},
    database,
    entities::{
        amazon_cred, flipkart_cred, shopify_cred, shopify_oauth_confirm, shopify_oauth_state, users,
    },
    marketplace::{Marketplace, Tenant, seller_label, shopify},
    state::AppState,
};

type Error = Box<dyn std::error::Error>;
type CommandResult = Result<(), Error>;

const USAGE: &str = "usage:
  check
  migrate [--check]
  issue-secret <email> [name] [--org <organization>]
  connect <amazon|flipkart|shopify> <email>
  disconnect <amazon|flipkart|shopify> <email> [seller]
  sellers <email>
  shopify-authorize <email> <shop>
  fetch-orders <amazon|flipkart|shopify> <email> <from> <to> [seller]
  fetch-order <amazon|flipkart|shopify> <email> <order-id> [seller]
  fetch-stock <amazon|flipkart|shopify> <email> [sku,sku,..|all] [seller]";

/// Run the command the arguments name, then exit the process on failure.
pub async fn run(args: &[String]) {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(args.as_slice(), ["help" | "--help" | "-h"]) {
        println!("{USAGE}");
        return;
    }
    let config = match AppConfig::from_env() {
        Ok(config) => Arc::new(config),
        Err(problem) => {
            eprintln!("error: configuration: {problem}");
            std::process::exit(1);
        }
    };
    let result = match args.as_slice() {
        ["check"] => check(&config).await,
        ["migrate"] => migrate(&config, false).await,
        ["migrate", "--check"] => migrate(&config, true).await,
        ["issue-secret", email] => issue_secret(&config, email, None, None).await,
        ["issue-secret", email, "--org", org] => {
            issue_secret(&config, email, None, Some(org)).await
        }
        ["issue-secret", email, name] => issue_secret(&config, email, Some(name), None).await,
        ["issue-secret", email, name, "--org", org] => {
            issue_secret(&config, email, Some(name), Some(org)).await
        }
        ["connect", marketplace, email] => connect(&config, marketplace, email).await,
        ["disconnect", marketplace, email] => disconnect(&config, marketplace, email, None).await,
        ["disconnect", marketplace, email, seller] => {
            disconnect(&config, marketplace, email, Some(seller)).await
        }
        ["sellers", email] => sellers(&config, email).await,
        ["shopify-authorize", email, shop] => shopify_authorize(&config, email, shop).await,
        ["fetch-orders", marketplace, email, from, to] => {
            fetch(&config, marketplace, email, Fetch::Range(from, to), None).await
        }
        ["fetch-orders", marketplace, email, from, to, seller] => {
            fetch(
                &config,
                marketplace,
                email,
                Fetch::Range(from, to),
                Some(seller),
            )
            .await
        }
        ["fetch-order", marketplace, email, order_id] => {
            fetch(&config, marketplace, email, Fetch::One(order_id), None).await
        }
        ["fetch-order", marketplace, email, order_id, seller] => {
            fetch(
                &config,
                marketplace,
                email,
                Fetch::One(order_id),
                Some(seller),
            )
            .await
        }
        ["fetch-stock", marketplace, email] => {
            fetch(&config, marketplace, email, Fetch::Stock("all"), None).await
        }
        ["fetch-stock", marketplace, email, skus] => {
            fetch(&config, marketplace, email, Fetch::Stock(skus), None).await
        }
        ["fetch-stock", marketplace, email, skus, seller] => {
            fetch(
                &config,
                marketplace,
                email,
                Fetch::Stock(skus),
                Some(seller),
            )
            .await
        }
        _ => Err(format!("unknown command.\n{USAGE}").into()),
    };

    if let Err(err) = result {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

async fn open(config: &AppConfig) -> Result<DatabaseConnection, Error> {
    let pool = database::connect(&config.database_url).await?;
    Ok(database::orm(&pool))
}

// ---------------------------------------------------------------------------
// check
// ---------------------------------------------------------------------------

async fn check(config: &AppConfig) -> CommandResult {
    let mut failed = false;
    for problem in config.production_problems() {
        eprintln!("problem: APP_ENV=production, but {problem}");
        failed = true;
    }
    match database::connect(&config.database_url).await {
        Ok(pool) => {
            eprintln!("database: reachable");
            match database::pending(&pool).await {
                Ok(pending) if pending.is_empty() => eprintln!("migrations: up to date"),
                Ok(pending) => {
                    for (version, name) in pending {
                        eprintln!("migrations: {version:04}_{name} is pending (run migrate)");
                    }
                }
                Err(err) => {
                    eprintln!("problem: could not read the applied migrations: {err}");
                    failed = true;
                }
            }
        }
        Err(err) => {
            eprintln!("problem: the database is unreachable: {err}");
            failed = true;
        }
    }
    eprintln!(
        "environment: {}",
        if config.is_production() {
            "production"
        } else {
            "development"
        }
    );
    if failed {
        return Err("the checks failed".into());
    }
    eprintln!("ok");
    Ok(())
}

// ---------------------------------------------------------------------------
// migrate
// ---------------------------------------------------------------------------

async fn migrate(config: &AppConfig, check: bool) -> CommandResult {
    let report = database::migrate(&config.database_url, &config.keyring, check)
        .await
        .map_err(|err| err.to_string())?;

    if report.baselined {
        eprintln!("recorded 0001_initial as applied (the database was built by the old sync)");
    }
    let verb = if check { "would apply" } else { "applied" };
    for (version, name) in &report.migrations {
        eprintln!("{verb} {version:04}_{name}");
    }
    if report.resealed > 0 {
        eprintln!(
            "resealed {} stored secret(s) in the current format and key",
            report.resealed
        );
    }
    match (report.migrations.is_empty(), check) {
        (true, _) => eprintln!("the database is up to date"),
        (false, true) => {
            eprintln!("nothing was changed (--check); run migrate to apply");
            std::process::exit(1);
        }
        (false, false) => eprintln!("the database is now up to date"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// issue-secret
// ---------------------------------------------------------------------------

/// Issue a new API secret and print it once. Only its hash is stored.
async fn issue_secret(
    config: &AppConfig,
    email: &str,
    name: Option<&str>,
    org: Option<&str>,
) -> CommandResult {
    let db = open(config).await?;
    let issued = auth::issue_secret(&db, email, name, org).await?;

    if issued.org_created {
        eprintln!("created organization {}", issued.org_id);
    }
    if issued.user_created {
        eprintln!(
            "created user {} in organization {}",
            issued.user_id, issued.org_id
        );
    }
    eprintln!("previous secret (if any) is now inactive; store this one, it is not shown again");
    println!("user_id={}", issued.user_id);
    println!("secret={}", issued.secret);
    Ok(())
}

// ---------------------------------------------------------------------------
// connect / disconnect / sellers
// ---------------------------------------------------------------------------

/// The active user with this email: (user ID, organization ID).
async fn find_user(db: &DatabaseConnection, email: &str) -> Result<(String, String), Error> {
    let user = users::Entity::find()
        .filter(Expr::cust_with_values("lower(email) = lower($1)", [email]))
        .filter(users::Column::IsActive.eq(true))
        .one(db)
        .await?
        .ok_or_else(|| format!("no active user has the email {email}; run issue-secret first"))?;
    Ok((user.id, user.org_id))
}

/// A new ID for a seller account row (a-01, f-01, s-01...), taken before the
/// row is written because its secrets are sealed to it.
async fn new_id(db: &impl ConnectionTrait, prefix: &str, sequence: &str) -> Result<String, Error> {
    let row = db
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            db.get_database_backend(),
            "SELECT make_id($1, nextval($2::regclass)) AS id",
            [prefix.into(), sequence.into()],
        ))
        .await?
        .ok_or("could not make an ID")?;
    Ok(row.try_get::<String>("", "id")?)
}

/// Which row a connection goes to: the organization's own active row for
/// this seller (replaced), or a new one. A seller active in another
/// organization is refused.
fn row_for<T>(
    existing: Option<T>,
    org_of: impl Fn(&T) -> &str,
    id_of: impl Fn(&T) -> String,
    org_id: &str,
    seller: &str,
) -> Result<Option<String>, Error> {
    match existing {
        Some(row) if org_of(&row) != org_id => Err(format!(
            "{seller} is connected to another organization ({}); disconnect it there first",
            org_of(&row)
        )
        .into()),
        Some(row) => Ok(Some(id_of(&row))),
        None => Ok(None),
    }
}

async fn connect(config: &AppConfig, marketplace: &str, email: &str) -> CommandResult {
    let db = open(config).await?;
    let (user_id, org_id) = find_user(&db, email).await?;
    let keys = &config.keyring;

    let credential_id = match marketplace {
        "amazon" => connect_amazon(&db, keys, &user_id, &org_id).await?,
        "flipkart" => connect_flipkart(&db, keys, &user_id, &org_id).await?,
        "shopify" => connect_shopify(&db, keys, &user_id, &org_id, config.shopify_mock).await?,
        _ => return Err("marketplace must be amazon, flipkart or shopify".into()),
    };

    eprintln!("{marketplace} is connected for organization {org_id} (account {credential_id})");
    Ok(())
}

async fn disconnect(
    config: &AppConfig,
    marketplace: &str,
    email: &str,
    seller: Option<&str>,
) -> CommandResult {
    let db = open(config).await?;
    let (_, org_id) = find_user(&db, email).await?;
    let wanted = seller.map(seller_label);
    let pick = |label: String| wanted.as_ref().is_none_or(|w| *w == label);

    // The organization's accounts on that marketplace, as (id, label).
    let accounts: Vec<(String, String)> = match marketplace {
        "amazon" => amazon_cred::Entity::find()
            .filter(amazon_cred::Column::OrgId.eq(&org_id))
            .all(&db)
            .await?
            .into_iter()
            .map(|row| (row.id, row.seller_id))
            .collect(),
        "flipkart" => flipkart_cred::Entity::find()
            .filter(flipkart_cred::Column::OrgId.eq(&org_id))
            .all(&db)
            .await?
            .into_iter()
            .map(|row| (row.id, row.seller_id))
            .collect(),
        "shopify" => shopify_cred::Entity::find()
            .filter(shopify_cred::Column::OrgId.eq(&org_id))
            .all(&db)
            .await?
            .into_iter()
            .map(|row| (row.id, row.shop_domain))
            .collect(),
        _ => return Err("marketplace must be amazon, flipkart or shopify".into()),
    };
    let chosen: Vec<(String, String)> = accounts
        .into_iter()
        .filter(|(_, label)| pick(seller_label(label)))
        .collect();
    if chosen.is_empty() {
        eprintln!("{marketplace} was not connected for organization {org_id}");
        return Ok(());
    }
    if chosen.len() > 1 {
        let names: Vec<&str> = chosen.iter().map(|(_, label)| label.as_str()).collect();
        return Err(format!(
            "organization {org_id} has several {marketplace} accounts ({}); name the one to \
             disconnect",
            names.join(", ")
        )
        .into());
    }
    let (id, label) = &chosen[0];
    let tx = db.begin().await?;
    match marketplace {
        "amazon" => {
            amazon_cred::Entity::delete_by_id(id.clone())
                .exec(&tx)
                .await?;
        }
        "flipkart" => {
            flipkart_cred::Entity::delete_by_id(id.clone())
                .exec(&tx)
                .await?;
        }
        _ => {
            shopify_cred::Entity::delete_by_id(id.clone())
                .exec(&tx)
                .await?;
            // An authorization in progress for this store must not finish it.
            shopify_oauth_state::Entity::delete_many()
                .filter(shopify_oauth_state::Column::OrgId.eq(&org_id))
                .filter(shopify_oauth_state::Column::ShopDomain.eq(label))
                .exec(&tx)
                .await?;
            shopify_oauth_confirm::Entity::delete_many()
                .filter(shopify_oauth_confirm::Column::OrgId.eq(&org_id))
                .filter(shopify_oauth_confirm::Column::ShopDomain.eq(label))
                .exec(&tx)
                .await?;
        }
    }
    tx.commit().await?;
    eprintln!("{marketplace} {label} is disconnected for organization {org_id}");
    Ok(())
}

async fn sellers(config: &Arc<AppConfig>, email: &str) -> CommandResult {
    let db = open(config).await?;
    let (_, org_id) = find_user(&db, email).await?;
    let state = cli_state(config, db).await?;
    let list = crate::marketplace::sellers(&state, &org_id)
        .await
        .map_err(|err| err.parts().1)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({ "org_id": org_id, "sellers": list }))?
    );
    Ok(())
}

/// Shopify through OAuth: print the link where the seller approves the app.
async fn shopify_authorize(config: &AppConfig, email: &str, shop: &str) -> CommandResult {
    let db = open(config).await?;
    let (user_id, org_id) = find_user(&db, email).await?;
    let requester = shopify::oauth::Requester {
        user_id: &user_id,
        org_id: &org_id,
    };
    let url = shopify::oauth::begin(&db, config, requester, shop)
        .await
        .map_err(|err| err.parts().1)?;

    eprintln!("open this link within 10 minutes, signed in to Shopify as the store's owner:");
    println!("{url}");
    Ok(())
}

/// Amazon: the seller's SP-API app credentials and refresh token.
async fn connect_amazon(
    db: &DatabaseConnection,
    keys: &Keyring,
    user_id: &str,
    org_id: &str,
) -> Result<String, Error> {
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

    let tx = db.begin().await?;
    let existing = amazon_cred::Entity::find()
        .filter(amazon_cred::Column::SellerId.eq(&seller_id))
        .filter(amazon_cred::Column::IsActive.eq(true))
        .one(&tx)
        .await?;
    let reuse = row_for(
        existing,
        |r| r.org_id.as_str(),
        |r| r.id.clone(),
        org_id,
        &seller_id,
    )?;
    let id = match &reuse {
        Some(id) => id.clone(),
        None => new_id(&tx, "a", "amazon_cred_id_seq").await?,
    };
    let aad = |column| Aad::new(org_id, "amazon_cred", &id, column);
    // Reconnecting replaces the credentials and drops the old access token.
    let row = amazon_cred::ActiveModel {
        id: Set(id.clone()),
        org_id: Set(org_id.to_string()),
        user_id: Set(Some(user_id.to_string())),
        seller_id: Set(seller_id),
        region: Set(region),
        amazon_marketplace_ids: Set(marketplace_ids),
        client_id: Set(client_id),
        client_secret_enc: Set(seal(keys, &client_secret, aad("client_secret_enc"))?),
        refresh_token_enc: Set(seal(keys, &refresh_token, aad("refresh_token_enc"))?),
        access_token_enc: Set(None),
        access_token_expires_at: Set(None),
        is_active: Set(true),
        ..Default::default()
    };
    if reuse.is_some() {
        row.update(&tx).await?;
    } else {
        row.insert(&tx).await?;
    }
    tx.commit().await?;
    Ok(id)
}

/// Flipkart: the seller's API application ID and secret.
async fn connect_flipkart(
    db: &DatabaseConnection,
    keys: &Keyring,
    user_id: &str,
    org_id: &str,
) -> Result<String, Error> {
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

    let tx = db.begin().await?;
    let existing = flipkart_cred::Entity::find()
        .filter(flipkart_cred::Column::SellerId.eq(&seller_id))
        .filter(flipkart_cred::Column::IsActive.eq(true))
        .one(&tx)
        .await?;
    let reuse = row_for(
        existing,
        |r| r.org_id.as_str(),
        |r| r.id.clone(),
        org_id,
        &seller_id,
    )?;
    let id = match &reuse {
        Some(id) => id.clone(),
        None => new_id(&tx, "f", "flipkart_cred_id_seq").await?,
    };
    let aad = Aad::new(org_id, "flipkart_cred", &id, "app_secret_enc");
    let row = flipkart_cred::ActiveModel {
        id: Set(id.clone()),
        org_id: Set(org_id.to_string()),
        user_id: Set(Some(user_id.to_string())),
        seller_id: Set(seller_id),
        app_id: Set(app_id),
        app_secret_enc: Set(seal(keys, &app_secret, aad)?),
        access_token_enc: Set(None),
        access_token_expires_at: Set(None),
        is_active: Set(true),
        ..Default::default()
    };
    if reuse.is_some() {
        row.update(&tx).await?;
    } else {
        row.insert(&tx).await?;
    }
    tx.commit().await?;
    Ok(id)
}

/// Shopify without OAuth: either a permanent Admin API token (legacy custom
/// app) or the client ID and secret of the seller's own Dev Dashboard app.
/// To authorize our Shopify app instead, see `shopify_authorize`.
async fn connect_shopify(
    db: &DatabaseConnection,
    keys: &Keyring,
    user_id: &str,
    org_id: &str,
    mock: bool,
) -> Result<String, Error> {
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
    let access_token =
        ask_secret("Admin API access token (shpat_...). Leave empty to use a client ID and secret")
            .or_else(|_| Ok::<_, Error>(String::new()))?;

    let tx = db.begin().await?;
    let existing = shopify_cred::Entity::find()
        .filter(shopify_cred::Column::ShopDomain.eq(&shop_domain))
        .filter(shopify_cred::Column::IsActive.eq(true))
        .one(&tx)
        .await?;
    // In mock mode, never replace a real connection with a mock one.
    if mock && existing.as_ref().is_some_and(|row| !row.is_mock) {
        return Err(
            "this store has a real Shopify connection, and SHOPIFY_MOCK is on: turn \
                    SHOPIFY_MOCK off to replace it (nothing was changed)"
                .into(),
        );
    }
    let reuse = row_for(
        existing,
        |r| r.org_id.as_str(),
        |r| r.id.clone(),
        org_id,
        &shop_domain,
    )?;
    let id = match &reuse {
        Some(id) => id.clone(),
        None => shopify::oauth::new_id(&tx)
            .await
            .map_err(|err| err.parts().1)?,
    };
    let aad = |column| Aad::new(org_id, "shopify_cred", &id, column);

    // Exactly one of the two ways is stored; the other columns stay empty.
    let (access_token_enc, client_id, client_secret_enc) = if access_token.is_empty() {
        let client_id = ask("Client ID", None)?;
        let client_secret = ask_secret("Client secret")?;
        (
            None,
            Some(client_id),
            Some(seal(keys, &client_secret, aad("client_secret_enc"))?),
        )
    } else {
        (
            Some(seal(keys, &access_token, aad("access_token_enc"))?),
            None,
            None,
        )
    };

    let row = shopify_cred::ActiveModel {
        id: Set(id.clone()),
        org_id: Set(org_id.to_string()),
        user_id: Set(Some(user_id.to_string())),
        shop_domain: Set(shop_domain),
        access_token_enc: Set(access_token_enc),
        client_id: Set(client_id),
        client_secret_enc: Set(client_secret_enc),
        access_token_expires_at: Set(None),
        refresh_token_enc: Set(None),
        refresh_token_expires_at: Set(None),
        scopes: Set(None),
        auth_status: Set("authorized".to_string()),
        is_mock: Set(mock),
        is_active: Set(true),
        ..Default::default()
    };
    if reuse.is_some() {
        row.update(&tx).await?;
    } else {
        row.insert(&tx).await?;
    }
    tx.commit().await?;
    Ok(id)
}

fn seal(keys: &Keyring, secret: &str, aad: Aad<'_>) -> Result<Vec<u8>, Error> {
    keys.seal(secret, aad)
        .map_err(|_| "could not encrypt the credential".into())
}

// ---------------------------------------------------------------------------
// fetch-orders / fetch-order
// ---------------------------------------------------------------------------

enum Fetch<'a> {
    /// From and to dates, as YYYY-MM-DD.
    Range(&'a str, &'a str),
    One(&'a str),
    /// Comma-separated SKUs, or "all" for every listing (every page).
    Stock(&'a str),
}

async fn cli_state(config: &Arc<AppConfig>, db: DatabaseConnection) -> Result<AppState, Error> {
    let pool = db.get_postgres_connection_pool().clone();
    Ok(AppState::new(
        config.clone(),
        crate::marketplace::http::client(config.is_production())?,
        pool,
    ))
}

/// Fetch through the same code as the API handlers and print the result.
async fn fetch(
    config: &Arc<AppConfig>,
    marketplace: &str,
    email: &str,
    what: Fetch<'_>,
    seller: Option<&str>,
) -> CommandResult {
    let marketplace = Marketplace::parse(Some(marketplace)).map_err(|err| err.parts().1)?;
    let db = open(config).await?;
    let (user_id, org_id) = find_user(&db, email).await?;
    if config.marketplace_log_days > 0 {
        crate::marketplace::request_log::enable(db.clone());
    }
    let state = cli_state(config, db).await?;
    let tenant = Tenant {
        org_id,
        user_id,
        seller: seller.map(str::to_string),
    };

    let answer = match what {
        Fetch::Range(from, to) => {
            let date = |text: &str| {
                NaiveDate::parse_from_str(text, "%Y-%m-%d")
                    .map_err(|_| format!("{text} is not a date written as YYYY-MM-DD"))
            };
            let list = marketplace
                .orders_by_date_range(&state, &tenant, date(from)?, date(to)?)
                .await
                .map_err(|err| err.parts().1)?;
            json!({
                "seller_id": list.seller_id,
                "count": list.orders.len(),
                "complete": list.complete,
                "warnings": list.warnings,
                "orders": list.orders,
            })
        }
        Fetch::One(order_id) => {
            let lookup = marketplace
                .order_by_id(&state, &tenant, order_id)
                .await
                .map_err(|err| err.parts().1)?;
            json!({
                "seller_id": lookup.seller_id,
                "found": lookup.order.is_some(),
                "order": lookup.order,
            })
        }
        Fetch::Stock(skus) => {
            let skus = if skus == "all" { "" } else { skus };
            let mut query = crate::marketplace::stock::StockQuery {
                skus: crate::marketplace::stock::parse_skus(Some(skus))?,
                page: None,
            };
            // Every page, one after another (the terminal has no deadline,
            // but each answer stops at the page limit).
            let mut items = Vec::new();
            let mut not_found = Vec::new();
            let mut warnings = Vec::new();
            let seller_id = loop {
                let page = marketplace
                    .stock(&state, &tenant, &query)
                    .await
                    .map_err(|err| err.parts().1)?;
                items.extend(page.items);
                not_found.extend(page.not_found);
                warnings.extend(page.warnings);
                match page.next_page {
                    Some(next) if !page.complete => query.page = Some(next),
                    _ => break page.seller_id,
                }
            };
            json!({
                "seller_id": seller_id,
                "count": items.len(),
                "not_found": not_found,
                "warnings": warnings,
                "items": items,
            })
        }
    };
    crate::marketplace::request_log::flush().await;
    println!("{}", serde_json::to_string_pretty(&answer)?);
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Ask one question on the terminal. An empty answer takes the default; with
/// no default, an answer is required.
fn ask(question: &str, default: Option<&str>) -> Result<String, Error> {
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
fn ask_secret(question: &str) -> Result<String, Error> {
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

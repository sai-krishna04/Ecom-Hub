//! The database: the connection pool, the versioned migrations in
//! `migrations/`, and resealing stored secrets after a format or key change.
//!
//! ```text
//! marketplace-middleware migrate          apply new migrations, then reseal
//! marketplace-middleware migrate --check  list what would run; change nothing
//! ```
//!
//! Migrations are plain SQL files, numbered, append-only and checksummed by
//! sqlx (table `_sqlx_migrations`): a file that changed after it ran makes
//! `migrate` refuse. Each runs in its own transaction. `migrate` takes an
//! advisory lock, so two cannot run at once, and gives up after 15 seconds
//! waiting for that lock or for any table lock, instead of stalling live
//! traffic behind it.

use std::time::Duration;

use sea_orm::{DatabaseConnection, SqlxPostgresConnector};
use sqlx::{
    Connection, PgConnection, Row,
    migrate::{Migrate, Migrator},
    postgres::{PgConnectOptions, PgPool, PgPoolOptions},
};

use crate::crypto::{Aad, Freshness, Keyring};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Every file in `migrations/`, built into the binary.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The pool for terminal commands: a few connections are plenty.
pub async fn connect(database_url: &str) -> Result<PgPool, sqlx::Error> {
    connect_with(database_url, 5, Duration::from_secs(60)).await
}

/// The server's pool: `max` connections (DATABASE_MAX_CONNECTIONS, default
/// 20), so the request log and many sellers' fetches do not crowd out the
/// API's own checks. Idle connections are closed after 10 minutes and none
/// lives longer than 30, so a restarted database is picked up cleanly. No
/// statement may run longer than `statement_timeout`.
pub async fn connect_with(
    database_url: &str,
    max: u32,
    statement_timeout: Duration,
) -> Result<PgPool, sqlx::Error> {
    let options: PgConnectOptions = database_url.parse()?;
    let options = options.options([(
        "statement_timeout",
        format!("{}ms", statement_timeout.as_millis()),
    )]);
    let pool = PgPoolOptions::new()
        .max_connections(max)
        .idle_timeout(Duration::from_secs(600))
        .max_lifetime(Duration::from_secs(1800))
        // Give up after 5s instead of hanging if the database is unreachable.
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(options)
        .await?;

    // Startup check: run a trivial query to prove the connection really works.
    sqlx::query("SELECT 1").execute(&pool).await?;

    Ok(pool)
}

/// The typed (SeaORM) handle over the same pool.
pub fn orm(pool: &PgPool) -> DatabaseConnection {
    SqlxPostgresConnector::from_sqlx_postgres_pool(pool.clone())
}

/// What `migrate` did, or would do with `--check`.
#[derive(Debug, Default)]
pub struct Report {
    /// Migrations applied (or pending, with `--check`): version and description.
    pub migrations: Vec<(i64, String)>,
    /// A database built by the old model sync, recorded as being at 0001.
    pub baselined: bool,
    /// Secrets resealed into the current format or under the current key.
    pub resealed: usize,
}

/// Apply every new migration, then reseal secrets. With `check`, only
/// report the pending migrations.
pub async fn migrate(database_url: &str, keyring: &Keyring, check: bool) -> Result<Report, Error> {
    let mut conn = PgConnection::connect(database_url).await?;
    // Waiting for the migrate lock, or for a table a migration alters, ends
    // after 15 seconds with an error instead of blocking forever.
    sqlx::query("SET lock_timeout = '15s'")
        .execute(&mut conn)
        .await?;

    let mut report = Report::default();
    let pending = pending_on(&mut conn).await?;
    if check {
        report.migrations = pending;
        return Ok(report);
    }

    // A database built by the model sync that came before versioned
    // migrations: it already matches 0001 exactly. Record 0001 as applied
    // without running it; the rest run normally.
    if old_sync_database(&mut conn).await? {
        conn.lock().await?;
        conn.ensure_migrations_table(&MIGRATOR.table_name).await?;
        let first = MIGRATOR
            .iter()
            .find(|migration| migration.version == 1)
            .ok_or("migration 0001 is missing")?;
        conn.skip(&MIGRATOR.table_name, first).await?;
        conn.unlock().await?;
        report.baselined = true;
    }

    let to_run = pending_on(&mut conn).await?;
    MIGRATOR.run(&mut conn).await?;
    report.migrations = to_run;

    report.resealed = reseal(&mut conn, keyring).await?;
    Ok(report)
}

/// Migrations in the code that the database has not applied yet, as
/// (version, description). Read-only, for the startup warning.
pub async fn pending(pool: &PgPool) -> Result<Vec<(i64, String)>, Error> {
    let mut conn = pool.acquire().await?;
    pending_on(&mut conn).await
}

async fn pending_on(conn: &mut PgConnection) -> Result<Vec<(i64, String)>, Error> {
    let table_exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(MIGRATOR.table_name.as_ref())
        .fetch_one(&mut *conn)
        .await?;
    let applied: Vec<i64> = if table_exists {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT version FROM {} WHERE success",
            MIGRATOR.table_name
        )))
        .fetch_all(&mut *conn)
        .await?
    } else if old_sync_database(conn).await? {
        vec![1]
    } else {
        Vec::new()
    };
    Ok(MIGRATOR
        .iter()
        .filter(|migration| !migration.migration_type.is_down_migration())
        .filter(|migration| !applied.contains(&migration.version))
        .map(|migration| (migration.version, migration.description.to_string()))
        .collect())
}

/// Built by the old model sync: its bookkeeping table is there, sqlx's is not.
async fn old_sync_database(conn: &mut PgConnection) -> Result<bool, Error> {
    let row = sqlx::query(
        "SELECT to_regclass('schema_models') IS NOT NULL AS old_sync,
                to_regclass($1) IS NOT NULL AS versioned",
    )
    .bind(MIGRATOR.table_name.as_ref())
    .fetch_one(&mut *conn)
    .await?;
    Ok(row.try_get::<bool, _>("old_sync")? && !row.try_get::<bool, _>("versioned")?)
}

/// Every sealed column: table, column, and whether it may be NULL.
const SEALED: &[(&str, &str)] = &[
    ("amazon_cred", "client_secret_enc"),
    ("amazon_cred", "refresh_token_enc"),
    ("amazon_cred", "access_token_enc"),
    ("flipkart_cred", "app_secret_enc"),
    ("flipkart_cred", "access_token_enc"),
    ("shopify_cred", "access_token_enc"),
    ("shopify_cred", "client_secret_enc"),
    ("shopify_cred", "refresh_token_enc"),
];

/// Reseal every secret that is in the old format or under an earlier key,
/// in one transaction. Short-lived values (a pending Shopify code) in the old
/// format are deleted instead: they expire within minutes anyway.
async fn reseal(conn: &mut PgConnection, keyring: &Keyring) -> Result<usize, Error> {
    let mut tx = conn.begin().await?;
    let mut resealed = 0;
    for (table, column) in SEALED {
        // Table and column names come from the constant list above.
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT id, org_id, {column} AS sealed FROM {table}
              WHERE {column} IS NOT NULL FOR UPDATE"
        )))
        .fetch_all(&mut *tx)
        .await?;
        for row in rows {
            let id: String = row.try_get("id")?;
            let org_id: String = row.try_get("org_id")?;
            let sealed: Vec<u8> = row.try_get("sealed")?;
            let aad = Aad::new(&org_id, table, &id, column);
            // The header alone is not proof: an old-format value starts with
            // a random nonce, which can begin with the same two bytes.
            if keyring.freshness(&sealed) == Freshness::Current && keyring.opens(&sealed, aad) {
                continue;
            }
            let plain = keyring.open_any(&sealed, aad).map_err(|_| {
                format!(
                    "{table}.{column} of {id} cannot be opened with CREDENTIAL_KEY or \
                     CREDENTIAL_KEYS_PREVIOUS; nothing was changed"
                )
            })?;
            let fresh = keyring.seal(&plain, aad).map_err(|_| "could not encrypt")?;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE {table} SET {column} = $2 WHERE id = $1"
            )))
            .bind(&id)
            .bind(fresh)
            .execute(&mut *tx)
            .await?;
            resealed += 1;
        }
    }
    // Pending Shopify confirmations: only ever minutes old.
    let confirms = sqlx::query("SELECT confirm_hash, code_enc FROM shopify_oauth_confirm")
        .fetch_all(&mut *tx)
        .await?;
    for row in confirms {
        let sealed: Vec<u8> = row.try_get("code_enc")?;
        if keyring.freshness(&sealed) != Freshness::Current {
            sqlx::query("DELETE FROM shopify_oauth_confirm WHERE confirm_hash = $1")
                .bind(row.try_get::<Vec<u8>, _>("confirm_hash")?)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(resealed)
}

#[cfg(test)]
pub mod tests {
    //! Tests against a real database, run only when TEST_DATABASE_URL names
    //! one that may be emptied (its public schema is dropped and rebuilt).

    use super::*;
    use sea_orm::{EntityTrait, PaginatorTrait};

    /// A fresh database built from the migrations, or None (test skipped).
    pub async fn fresh_database() -> Option<String> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("skipped: TEST_DATABASE_URL is not set");
            return None;
        };
        let mut conn = PgConnection::connect(&url).await.expect("test database");
        sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
            .execute(&mut conn)
            .await
            .expect("reset the test database");
        Some(url)
    }

    /// One test at a time touches the shared test database.
    pub static DB_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn migrations_build_an_empty_database_and_run_once() {
        let _guard = DB_LOCK.lock().await;
        let Some(url) = fresh_database().await else {
            return;
        };
        let keyring = Keyring::new([1; 32], vec![]);

        let first = migrate(&url, &keyring, false).await.unwrap();
        assert_eq!(first.migrations.len(), MIGRATOR.iter().count());
        assert!(!first.baselined);
        let again = migrate(&url, &keyring, false).await.unwrap();
        assert!(again.migrations.is_empty());

        // Every entity reads its table: columns and types match.
        let pool = connect(&url).await.unwrap();
        let db = orm(&pool);
        use crate::entities::*;
        assert_eq!(marketplaces::Entity::find().count(&db).await.unwrap(), 3);
        organizations::Entity::find().all(&db).await.unwrap();
        users::Entity::find().all(&db).await.unwrap();
        credentials::Entity::find().all(&db).await.unwrap();
        amazon_cred::Entity::find().all(&db).await.unwrap();
        flipkart_cred::Entity::find().all(&db).await.unwrap();
        shopify_cred::Entity::find().all(&db).await.unwrap();
        shopify_oauth_state::Entity::find().all(&db).await.unwrap();
        shopify_oauth_confirm::Entity::find()
            .all(&db)
            .await
            .unwrap();
        marketplace_request_log::Entity::find()
            .all(&db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_database_from_the_old_sync_is_baselined_and_resealed() {
        let _guard = DB_LOCK.lock().await;
        let Some(url) = fresh_database().await else {
            return;
        };
        let mut conn = PgConnection::connect(&url).await.unwrap();
        // What the old sync built: 0001's schema, its bookkeeping table, a
        // user with an Amazon account sealed the old way (no header, no AAD).
        let first = MIGRATOR.iter().find(|m| m.version == 1).unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(first.sql.as_str().to_string()))
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::raw_sql("CREATE TABLE schema_models (model text PRIMARY KEY)")
            .execute(&mut conn)
            .await
            .unwrap();
        use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::Aead};
        let legacy = |text: &str| {
            let mut out = vec![5u8; 12];
            out.extend(
                Aes256Gcm::new(&[1u8; 32].into())
                    .encrypt(&Nonce::from([5u8; 12]), text.as_bytes())
                    .unwrap(),
            );
            out
        };
        sqlx::query("INSERT INTO users (name, email) VALUES ('Ravi', 'r@x.in')")
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO amazon_cred (user_id, seller_id, region, client_id, client_secret_enc,
                                      refresh_token_enc, amazon_marketplace_ids)
             VALUES ('u-01', 'A1', 'eu', 'cid', $1, $2, '{A21TJRUUN4KGV}')",
        )
        .bind(legacy("secret"))
        .bind(legacy("Atzr|refresh"))
        .execute(&mut conn)
        .await
        .unwrap();

        let keyring = Keyring::new([1; 32], vec![]);
        let report = migrate(&url, &keyring, false).await.unwrap();
        assert!(report.baselined);
        assert_eq!(report.resealed, 2);
        assert!(report.migrations.iter().all(|(version, _)| *version != 1));

        let row = sqlx::query("SELECT org_id, refresh_token_enc FROM amazon_cred")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let org: String = row.get("org_id");
        let sealed: Vec<u8> = row.get("refresh_token_enc");
        let aad = Aad::new(&org, "amazon_cred", "a-01", "refresh_token_enc");
        assert_eq!(keyring.open(&sealed, aad).unwrap(), "Atzr|refresh");

        // Rotation: a new key, the old one kept as previous.
        let rotated = Keyring::new([2; 32], vec![[1; 32]]);
        assert_eq!(migrate(&url, &rotated, false).await.unwrap().resealed, 2);
        assert_eq!(migrate(&url, &rotated, false).await.unwrap().resealed, 0);
    }
}

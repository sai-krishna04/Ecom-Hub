//! Keeping the database in step with the models (`models`), like Frappe's
//! `bench migrate`.
//!
//! ```text
//! marketplace-middleware migrate            sync every model whose version changed
//! marketplace-middleware migrate --check    only report what would change
//! marketplace-middleware migrate --force    sync every model, changed or not
//! ```
//!
//! Every model has a version: a fingerprint of its definition, so editing a
//! model changes it automatically. The table `schema_models` records, per
//! model, the version the database was last synced to:
//!
//! ```text
//! model           | version      | synced_at
//! users           | 3f9c2a7b1e04 | 2026-11-27 12:00:00+05:30
//! shopify_cred    | 81d0c4e9aa52 | 2026-11-27 12:00:00+05:30
//! (functions)     | 0b7e19d2c3f6 | ...
//! ```
//!
//! `migrate` compares the two and syncs only the models that differ (or whose
//! table is missing). Syncing a table creates it, or adds missing columns and
//! corrects their type, NOT NULL and default, then rebuilds its constraints
//! and indexes from the model. Columns and tables that are no longer in the
//! models are reported, never dropped: the sync does not delete data.
//!
//! Everything happens in one transaction, under a lock, so a failed migrate
//! changes nothing and two cannot run at once.

mod model;
pub mod models;

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Row, Transaction};

use model::{Column, Table};
use models::{FIXTURES, FUNCTIONS, TABLES};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// The name `schema_models` uses for the shared SQL functions.
const FUNCTIONS_MODEL: &str = "(functions)";

/// What a migrate did, or would do with `--check`.
#[derive(Debug, Default)]
pub struct Report {
    /// Models synced: name, version recorded before (if any), new version.
    pub synced: Vec<(String, Option<String>, String)>,
    /// The SQL statements that ran, in order.
    pub statements: Vec<String>,
    /// Things the sync left alone on purpose (columns or tables not in the models).
    pub warnings: Vec<String>,
}

impl Report {
    pub fn is_empty(&self) -> bool {
        self.synced.is_empty() && self.statements.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    /// Sync and commit.
    Apply,
    /// Sync inside the transaction, report, then roll everything back.
    Check,
}

/// Sync the database with the models.
pub async fn migrate(pool: &PgPool, mode: Mode, force: bool) -> Result<Report, Error> {
    let mut tx = pool.begin().await?;
    // One migrate at a time, and do not wait forever behind a running query.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('marketplace-middleware migrate'))")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL lock_timeout = '15s'")
        .execute(&mut *tx)
        .await?;

    let mut run = Run {
        tx,
        report: Report::default(),
    };
    run.sync(force).await?;

    if mode == Mode::Apply {
        run.tx.commit().await?;
    } else {
        run.tx.rollback().await?;
    }
    Ok(run.report)
}

/// The models whose version in the database differs from the code, as
/// (model, version in the database, version in the code). Read-only, for
/// the startup warning and `migrate --check`.
pub async fn pending(pool: &PgPool) -> Result<Vec<(String, Option<String>, String)>, Error> {
    let exists: bool = sqlx::query_scalar("SELECT to_regclass('schema_models') IS NOT NULL")
        .fetch_one(pool)
        .await?;
    let recorded: BTreeMap<String, String> = if exists {
        sqlx::query("SELECT model, version FROM schema_models")
            .fetch_all(pool)
            .await?
            .iter()
            .map(|row| Ok((row.try_get("model")?, row.try_get("version")?)))
            .collect::<Result<_, sqlx::Error>>()?
    } else {
        BTreeMap::new()
    };

    let mut differ = Vec::new();
    for (name, version) in code_versions() {
        let db = recorded.get(&name).cloned();
        if db.as_deref() != Some(version.as_str()) {
            differ.push((name, db, version));
        }
    }
    Ok(differ)
}

/// Every model with its version, as the code defines it.
pub fn code_versions() -> Vec<(String, String)> {
    let mut versions = vec![(FUNCTIONS_MODEL.to_string(), functions_version())];
    versions.extend(
        TABLES
            .iter()
            .map(|table| (table.name.to_string(), table_version(table))),
    );
    versions
}

// ---------------------------------------------------------------------------
// Versions: a fingerprint of everything a model defines
// ---------------------------------------------------------------------------

fn fingerprint(text: &str) -> String {
    hex::encode(&Sha256::digest(text.as_bytes())[..6])
}

fn table_version(table: &Table) -> String {
    let mut text = format!(
        "table {} seq {:?} pk {:?} trigger {}\n",
        table.name, table.id_sequence, table.primary_key, table.updated_at_trigger
    );
    for column in table.columns {
        text.push_str(&format!(
            "column {} {} {} {:?}\n",
            column.name, column.ty, column.not_null, column.default
        ));
    }
    for constraint in table.constraints {
        text.push_str(&format!(
            "constraint {} {}\n",
            constraint.name, constraint.definition
        ));
    }
    for index in table.indexes {
        text.push_str(&format!("index {} {}\n", index.name, index.definition));
    }
    fingerprint(&text)
}

fn functions_version() -> String {
    let text: String = FUNCTIONS
        .iter()
        .map(|function| format!("{}\n{}\n", function.signature, function.sql))
        .collect();
    fingerprint(&text)
}

// ---------------------------------------------------------------------------
// The sync
// ---------------------------------------------------------------------------

struct Run {
    tx: Transaction<'static, Postgres>,
    report: Report,
}

impl Run {
    fn conn(&mut self) -> &mut PgConnection {
        &mut self.tx
    }

    /// Run one statement and note it in the report.
    async fn exec(&mut self, sql: String) -> Result<u64, Error> {
        let done = sqlx::raw_sql(AssertSqlSafe(sql.clone()))
            .execute(self.conn())
            .await
            .map_err(|err| format!("{err}\n  while running: {sql}"))?;
        self.report.statements.push(sql);
        Ok(done.rows_affected())
    }

    async fn sync(&mut self, force: bool) -> Result<(), Error> {
        self.exec_quiet(
            "CREATE TABLE IF NOT EXISTS schema_models (
                 model      TEXT PRIMARY KEY,
                 version    TEXT NOT NULL,
                 synced_at  TIMESTAMPTZ NOT NULL DEFAULT now()
             )",
        )
        .await?;
        let recorded: BTreeMap<String, String> =
            sqlx::query("SELECT model, version FROM schema_models")
                .fetch_all(self.conn())
                .await?
                .iter()
                .map(|row| Ok((row.try_get("model")?, row.try_get("version")?)))
                .collect::<Result<_, sqlx::Error>>()?;
        let needs = |name: &str, version: &str| {
            force || recorded.get(name).map(String::as_str) != Some(version)
        };

        // 1. Shared functions; the tables' defaults and triggers use them.
        let version = functions_version();
        if needs(FUNCTIONS_MODEL, &version) {
            for function in FUNCTIONS {
                self.exec(function.sql.to_string()).await?;
            }
            self.record(FUNCTIONS_MODEL, recorded.get(FUNCTIONS_MODEL), &version)
                .await?;
        }

        // 2. Tables whose version changed, or that are missing.
        let mut changed: Vec<&Table> = Vec::new();
        for table in TABLES {
            if needs(table.name, &table_version(table)) || !self.table_exists(table.name).await? {
                changed.push(table);
            }
        }
        // A column whose type changes cannot keep a foreign key from another
        // table pointing at it: rebuild those tables' constraints too.
        let retyped = self.retyped_columns(&changed).await?;
        for table in TABLES {
            let points_to_retyped = table.constraints.iter().any(|constraint| {
                retyped
                    .iter()
                    .any(|(target, column)| references(constraint.definition, target, column))
            });
            if points_to_retyped && !changed.iter().any(|known| known.name == table.name) {
                changed.push(table);
            }
        }

        // a. Take the old constraints and indexes off, so that column changes
        //    below (types above all) are not blocked by them.
        for table in &changed {
            if self.table_exists(table.name).await? {
                self.drop_constraints_and_indexes(table).await?;
            }
        }
        // b. Columns, for every table, so that each constraint added below
        //    finds the columns and the tables it refers to.
        for table in &changed {
            self.sync_columns(table).await?;
        }
        // c. Constraints and indexes exactly as the models say.
        for table in &changed {
            self.add_constraints_and_indexes(table).await?;
            self.record(table.name, recorded.get(table.name), &table_version(table))
                .await?;
        }

        // 3. Rows every database must have.
        for fixture in FIXTURES {
            let affected = sqlx::raw_sql(AssertSqlSafe(*fixture))
                .execute(self.conn())
                .await?
                .rows_affected();
            if affected > 0 {
                self.report.statements.push(fixture.to_string());
            }
        }

        // 4. What the models no longer describe: reported, never dropped.
        let known: BTreeSet<&str> = TABLES.iter().map(|table| table.name).collect();
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT relname::text FROM pg_class
              WHERE relnamespace = current_schema()::regnamespace AND relkind = 'r'
              ORDER BY 1",
        )
        .fetch_all(self.conn())
        .await?;
        for table in tables {
            if !known.contains(table.as_str()) && table != "schema_models" {
                self.report.warnings.push(format!(
                    "table {table} is not in the models; it was left as it is"
                ));
            }
        }
        Ok(())
    }

    /// A statement that is part of the bookkeeping, not of the report.
    async fn exec_quiet(&mut self, sql: &'static str) -> Result<(), Error> {
        sqlx::raw_sql(sql).execute(self.conn()).await?;
        Ok(())
    }

    async fn record(
        &mut self,
        model: &str,
        before: Option<&String>,
        version: &str,
    ) -> Result<(), Error> {
        sqlx::query(
            "INSERT INTO schema_models (model, version) VALUES ($1, $2)
             ON CONFLICT (model) DO UPDATE
                SET version = EXCLUDED.version, synced_at = now()",
        )
        .bind(model)
        .bind(version)
        .execute(self.conn())
        .await?;
        self.report
            .synced
            .push((model.to_string(), before.cloned(), version.to_string()));
        Ok(())
    }

    async fn table_exists(&mut self, name: &str) -> Result<bool, Error> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_class
                             WHERE relname = $1 AND relkind = 'r'
                               AND relnamespace = current_schema()::regnamespace)",
        )
        .bind(name)
        .fetch_one(self.conn())
        .await?)
    }

    /// Create the table, or bring its columns in line with the model.
    async fn sync_columns(&mut self, table: &Table) -> Result<(), Error> {
        let name = table.name;
        if let Some(sequence) = table.id_sequence {
            self.exec(format!("CREATE SEQUENCE IF NOT EXISTS {sequence}"))
                .await?;
        }

        if !self.table_exists(name).await? {
            let mut lines: Vec<String> = table.columns.iter().map(column_sql).collect();
            lines.push(format!(
                "CONSTRAINT {name}_pkey PRIMARY KEY ({})",
                table.primary_key.join(", ")
            ));
            self.exec(format!(
                "CREATE TABLE {name} (\n    {}\n)",
                lines.join(",\n    ")
            ))
            .await?;
        } else {
            self.reconcile_columns(table).await?;
        }

        if let Some(sequence) = table.id_sequence {
            self.exec(format!("ALTER SEQUENCE {sequence} OWNED BY {name}.id"))
                .await?;
        }
        if table.updated_at_trigger {
            self.exec(format!(
                "CREATE OR REPLACE TRIGGER {name}_set_updated_at BEFORE UPDATE ON {name}
                     FOR EACH ROW EXECUTE FUNCTION set_updated_at()"
            ))
            .await?;
        } else {
            self.exec(format!(
                "DROP TRIGGER IF EXISTS {name}_set_updated_at ON {name}"
            ))
            .await?;
        }
        self.ensure_primary_key(table).await?;
        Ok(())
    }

    async fn reconcile_columns(&mut self, table: &Table) -> Result<(), Error> {
        let name = table.name;
        let rows = sqlx::query(
            "SELECT a.attname::text AS name,
                    format_type(a.atttypid, a.atttypmod) AS ty,
                    a.attnotnull AS not_null,
                    a.atthasdef AS has_default
               FROM pg_attribute a
              WHERE a.attrelid = (quote_ident(current_schema()) || '.' || $1)::regclass
                AND a.attnum > 0 AND NOT a.attisdropped",
        )
        .bind(name)
        .fetch_all(self.conn())
        .await?;
        let mut existing = BTreeMap::new();
        for row in rows {
            let column: String = row.try_get("name")?;
            let ty: String = row.try_get("ty")?;
            let not_null: bool = row.try_get("not_null")?;
            let has_default: bool = row.try_get("has_default")?;
            existing.insert(column, (ty, not_null, has_default));
        }

        for column in table.columns {
            let col = column.name;
            let Some((ty, not_null, has_default)) = existing.remove(col) else {
                self.exec(format!(
                    "ALTER TABLE {name} ADD COLUMN {}",
                    column_sql(column)
                ))
                .await
                .map_err(|err| {
                    if column.not_null && column.default.is_none() {
                        format!(
                            "{err}\n  {name}.{col} is NOT NULL without a default: if the \
                                 table has rows, fill the column first, or give it a default"
                        )
                        .into()
                    } else {
                        err
                    }
                })?;
                continue;
            };
            if ty != column.ty {
                // The old default may not fit the new type; it is set again below.
                if has_default {
                    self.exec(format!(
                        "ALTER TABLE {name} ALTER COLUMN {col} DROP DEFAULT"
                    ))
                    .await?;
                }
                // No USING cast: an explicit cast would silently cut or round
                // values that do not fit, while this way PostgreSQL refuses.
                self.exec(format!(
                    "ALTER TABLE {name} ALTER COLUMN {col} TYPE {ty}",
                    ty = column.ty
                ))
                .await
                .map_err(|err| {
                    format!(
                        "{err}\n  {name}.{col} cannot become {ty} by itself (the values do \
                         not fit, or need converting): change it with your own SQL first",
                        ty = column.ty
                    )
                })?;
            }
            match column.default {
                Some(default) => {
                    self.exec(format!(
                        "ALTER TABLE {name} ALTER COLUMN {col} SET DEFAULT {default}"
                    ))
                    .await?;
                }
                None if has_default => {
                    self.exec(format!(
                        "ALTER TABLE {name} ALTER COLUMN {col} DROP DEFAULT"
                    ))
                    .await?;
                }
                None => {}
            }
            if not_null != column.not_null {
                let change = if column.not_null { "SET" } else { "DROP" };
                self.exec(format!(
                    "ALTER TABLE {name} ALTER COLUMN {col} {change} NOT NULL"
                ))
                .await?;
            }
        }

        for column in existing.keys() {
            self.report.warnings.push(format!(
                "column {name}.{column} is not in the model; it was left as it is"
            ));
        }
        Ok(())
    }

    /// Drop the table's constraints (except its primary key, which other
    /// tables' foreign keys rely on) and its other indexes, so that they can
    /// be rebuilt exactly as the model says. Primary keys are checked later,
    /// in `ensure_primary_key`.
    async fn drop_constraints_and_indexes(&mut self, table: &Table) -> Result<(), Error> {
        let name = table.name;
        let constraints: Vec<String> = sqlx::query_scalar(
            "SELECT conname::text FROM pg_constraint
              WHERE conrelid = (quote_ident(current_schema()) || '.' || $1)::regclass
                AND contype IN ('c', 'u', 'f', 'x')
              ORDER BY conname",
        )
        .bind(name)
        .fetch_all(self.conn())
        .await?;
        for constraint in constraints {
            self.exec(format!("ALTER TABLE {name} DROP CONSTRAINT {constraint}"))
                .await?;
        }

        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT i.relname::text
               FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid
              WHERE x.indrelid = (quote_ident(current_schema()) || '.' || $1)::regclass
                AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = x.indexrelid)
              ORDER BY 1",
        )
        .bind(name)
        .fetch_all(self.conn())
        .await?;
        for index in indexes {
            self.exec(format!("DROP INDEX {index}")).await?;
        }

        Ok(())
    }

    /// Add the primary key if it is missing. One on other columns cannot be
    /// fixed by the sync: the tables that point to it would have to change too.
    async fn ensure_primary_key(&mut self, table: &Table) -> Result<(), Error> {
        let name = table.name;
        let primary_key: Option<Vec<String>> = sqlx::query_scalar(
            "SELECT array_agg(a.attname::text ORDER BY k.ord)
               FROM pg_constraint c
               CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
               JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
              WHERE c.conrelid = (quote_ident(current_schema()) || '.' || $1)::regclass
                AND c.contype = 'p'",
        )
        .bind(name)
        .fetch_one(self.conn())
        .await?;
        match primary_key {
            None => {
                self.exec(format!(
                    "ALTER TABLE {name} ADD CONSTRAINT {name}_pkey PRIMARY KEY ({})",
                    table.primary_key.join(", ")
                ))
                .await?;
            }
            Some(columns) if columns != table.primary_key => {
                return Err(format!(
                    "the primary key of {name} is ({}) in the database but ({}) in the \
                     model; change it by hand",
                    columns.join(", "),
                    table.primary_key.join(", ")
                )
                .into());
            }
            Some(_) => {}
        }
        Ok(())
    }

    /// The (table, column) pairs among `tables` whose type in the database
    /// differs from the model.
    async fn retyped_columns(&mut self, tables: &[&Table]) -> Result<Vec<(String, String)>, Error> {
        let mut retyped = Vec::new();
        for table in tables {
            let rows = sqlx::query(
                "SELECT a.attname::text AS name, format_type(a.atttypid, a.atttypmod) AS ty
                   FROM pg_attribute a
                  WHERE a.attrelid = to_regclass(quote_ident(current_schema()) || '.' || $1)
                    AND a.attnum > 0 AND NOT a.attisdropped",
            )
            .bind(table.name)
            .fetch_all(self.conn())
            .await?;
            for row in rows {
                let column: String = row.try_get("name")?;
                let ty: String = row.try_get("ty")?;
                if table
                    .columns
                    .iter()
                    .any(|model| model.name == column && model.ty != ty)
                {
                    retyped.push((table.name.to_string(), column));
                }
            }
        }
        Ok(retyped)
    }

    async fn add_constraints_and_indexes(&mut self, table: &Table) -> Result<(), Error> {
        let name = table.name;
        for constraint in table.constraints {
            self.exec(format!(
                "ALTER TABLE {name} ADD CONSTRAINT {} {}",
                constraint.name, constraint.definition
            ))
            .await
            .map_err(|err| {
                format!(
                    "{err}\n  existing rows of {name} do not satisfy {}; fix them first",
                    constraint.name
                )
            })?;
        }
        for index in table.indexes {
            self.exec(index.definition.to_string()).await?;
        }
        Ok(())
    }
}

/// Whether a constraint definition is a foreign key to `table(column)`.
fn references(definition: &str, table: &str, column: &str) -> bool {
    let compact: String = definition.split_whitespace().collect::<Vec<_>>().join(" ");
    compact.contains(&format!("REFERENCES {table}({column})"))
        || compact.contains(&format!("REFERENCES {table} ({column})"))
}

/// "name type [NOT NULL] [DEFAULT expr]".
fn column_sql(column: &Column) -> String {
    let mut sql = format!("{} {}", column.name, column.ty);
    if column.not_null {
        sql.push_str(" NOT NULL");
    }
    if let Some(default) = column.default {
        sql.push_str(&format!(" DEFAULT {default}"));
    }
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_stable_and_change_with_the_model() {
        const ONLY_ID: &[Column] = &[Column::required("id", "text")];
        let first = code_versions();
        assert_eq!(first, code_versions());
        assert_eq!(first.len(), TABLES.len() + 1);

        let users = &TABLES[0];
        let changed = Table {
            name: users.name,
            id_sequence: users.id_sequence,
            columns: ONLY_ID,
            primary_key: users.primary_key,
            constraints: users.constraints,
            indexes: users.indexes,
            updated_at_trigger: users.updated_at_trigger,
        };
        assert_ne!(table_version(users), table_version(&changed));
    }

    #[test]
    fn foreign_keys_are_matched_to_their_target() {
        let fk = "FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE";
        assert!(references(fk, "users", "id"));
        assert!(!references(fk, "marketplaces", "id"));
        assert!(!references(fk, "users", "email"));
    }

    #[test]
    fn tables_come_after_the_tables_they_point_to() {
        let mut seen = BTreeSet::new();
        for table in TABLES {
            for constraint in table.constraints {
                if let Some(rest) = constraint.definition.split("REFERENCES ").nth(1) {
                    let target = rest.split('(').next().unwrap().trim();
                    assert!(
                        seen.contains(target) || target == table.name,
                        "{} points to {target}, which comes later",
                        table.name
                    );
                }
            }
            seen.insert(table.name);
        }
    }

    /// Against a real database, in a schema of its own that is dropped at the
    /// end. Runs only when TEST_DATABASE_URL is set.
    #[tokio::test]
    async fn migrate_builds_an_empty_database_and_is_idempotent() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("skipped: TEST_DATABASE_URL is not set");
            return;
        };
        let schema = format!("migrate_test_{}", std::process::id());
        let admin = PgPool::connect(&url).await.unwrap();
        // Schemas left by an earlier run that failed before cleaning up.
        let leftovers: Vec<String> = sqlx::query_scalar(
            "SELECT nspname::text FROM pg_namespace WHERE nspname LIKE 'migrate\\_test\\_%'",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        for leftover in leftovers {
            sqlx::raw_sql(AssertSqlSafe(format!("DROP SCHEMA {leftover} CASCADE")))
                .execute(&admin)
                .await
                .unwrap();
        }
        sqlx::raw_sql(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let options: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.options([("search_path", schema.as_str())]))
            .await
            .unwrap();

        let result = async {
            // A check on an empty database plans everything and keeps nothing.
            let check = migrate(&pool, Mode::Check, false).await?;
            assert_eq!(check.synced.len(), TABLES.len() + 1);
            assert_eq!(pending(&pool).await?.len(), TABLES.len() + 1);

            let first = migrate(&pool, Mode::Apply, false).await?;
            assert_eq!(first.synced.len(), TABLES.len() + 1);
            assert!(pending(&pool).await?.is_empty());

            // Nothing changed: nothing to do.
            let second = migrate(&pool, Mode::Apply, false).await?;
            assert!(second.is_empty(), "{:?}", second.statements);

            // A model the database is behind on is synced again.
            sqlx::query("UPDATE schema_models SET version = 'old' WHERE model = 'shopify_cred'")
                .execute(&pool)
                .await?;
            sqlx::query("ALTER TABLE shopify_cred DROP CONSTRAINT shopify_cred_oauth_check")
                .execute(&pool)
                .await?;
            sqlx::query("ALTER TABLE shopify_cred DROP COLUMN is_mock")
                .execute(&pool)
                .await?;
            let pending_now = pending(&pool).await?;
            assert_eq!(pending_now.len(), 1);
            assert_eq!(pending_now[0].0, "shopify_cred");
            let third = migrate(&pool, Mode::Apply, false).await?;
            assert_eq!(third.synced.len(), 1);
            let restored: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_constraint
                  WHERE conname = 'shopify_cred_oauth_check'
                    AND connamespace = current_schema()::regnamespace",
            )
            .fetch_one(&pool)
            .await?;
            assert_eq!(restored, 1);

            // A model that narrows a column is refused rather than cutting values.
            sqlx::raw_sql(
                "CREATE TABLE narrow_test (id text PRIMARY KEY, v text);
                 INSERT INTO narrow_test VALUES ('x', 'abcdef')",
            )
            .execute(&pool)
            .await?;
            const NARROW: Table = Table {
                name: "narrow_test",
                id_sequence: None,
                columns: &[
                    Column::required("id", "text"),
                    Column::optional("v", "character varying(3)"),
                ],
                primary_key: &["id"],
                constraints: &[],
                indexes: &[],
                updated_at_trigger: false,
            };
            let mut run = Run {
                tx: pool.begin().await?,
                report: Report::default(),
            };
            let refused = run.sync_columns(&NARROW).await;
            run.tx.rollback().await?;
            assert!(refused.is_err(), "narrowing must be refused");
            let kept: String = sqlx::query_scalar("SELECT v FROM narrow_test")
                .fetch_one(&pool)
                .await?;
            assert_eq!(kept, "abcdef");
            sqlx::query("DROP TABLE narrow_test").execute(&pool).await?;

            sqlx::query("ALTER TABLE users ALTER COLUMN name TYPE varchar(200)")
                .execute(&pool)
                .await?;
            sqlx::query("INSERT INTO users (name, email) VALUES ('A long name', 'a@example.com')")
                .execute(&pool)
                .await?;
            sqlx::query("UPDATE schema_models SET version = 'old' WHERE model = 'users'")
                .execute(&pool)
                .await?;
            // Back to text (widening), with the users FKs of four tables in place.
            let fourth = migrate(&pool, Mode::Apply, false).await?;
            assert_eq!(fourth.synced.len(), 1);
            let ty: String = sqlx::query_scalar(
                "SELECT format_type(atttypid, atttypmod) FROM pg_attribute
                  WHERE attrelid = 'users'::regclass AND attname = 'name'",
            )
            .fetch_one(&pool)
            .await?;
            assert_eq!(ty, "text");

            // Every model constraint exists exactly once.
            let constraints: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_constraint
                  WHERE connamespace = current_schema()::regnamespace
                    AND contype IN ('c', 'u', 'f')",
            )
            .fetch_one(&pool)
            .await?;
            let expected: usize = TABLES.iter().map(|table| table.constraints.len()).sum();
            assert_eq!(constraints as usize, expected);

            // The seeded rows are there, and the next marketplace ID is m-04.
            let next: String =
                sqlx::query_scalar("SELECT make_id('m', nextval('marketplaces_id_seq'))")
                    .fetch_one(&pool)
                    .await?;
            assert_eq!(next, "m-04");
            Ok::<_, Error>(())
        }
        .await;

        pool.close().await;
        sqlx::raw_sql(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .unwrap();
        result.unwrap();
    }
}

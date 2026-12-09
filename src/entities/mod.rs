//! Typed entities: one per table, generated to match `migrations/`. Queries
//! name columns through these (`amazon_cred::Column::OrgId`), so a renamed or
//! mistyped column is a compile error, not a runtime one.
//!
//! When a migration changes a table, change its entity in the same commit;
//! `entities_match_the_migrated_schema` (a test run against a database built
//! from the migrations) fails if the two drift apart.

pub mod amazon_cred;
pub mod credentials;
pub mod flipkart_cred;
pub mod marketplace_request_log;
pub mod marketplaces;
pub mod organizations;
pub mod shopify_cred;
pub mod shopify_oauth_confirm;
pub mod shopify_oauth_state;
pub mod users;

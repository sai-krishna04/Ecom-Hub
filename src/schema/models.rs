//! The database, described as models. `migrate` makes the database match
//! what is written here, the way Frappe's `bench migrate` syncs DocTypes:
//!
//! - a table or column that is missing is created;
//! - a column's type, NOT NULL or default that differs is changed;
//! - a constraint or index that differs is replaced, and one that is no longer
//!   listed is dropped;
//! - a table or column that is no longer listed is kept and reported; the
//!   sync never deletes data.
//!
//! Each model's version is a fingerprint of its definition, so it changes by
//! itself whenever the model is edited. The database records the version it
//! was last synced to (table `schema_models`), and `migrate` only touches the
//! models whose version differs.
//!
//! To change the schema, edit the model and run `marketplace-middleware
//! migrate`. Renaming a column, or filling a new NOT NULL column on a table
//! that has rows, needs a one-off SQL step the sync cannot guess.
//!
//! Types are written the way PostgreSQL's `format_type` prints them
//! ("timestamp with time zone", "text[]"), because that is how they are
//! compared.

use super::model::{Column, Constraint, Function, Index, Table};

const TS: &str = "timestamp with time zone";

/// `id TEXT` with a readable default such as u-01, from the table's sequence.
const fn id(default: &'static str) -> Column {
    Column::required("id", "text").default(default)
}
const IS_ACTIVE: Column = Column::required("is_active", "boolean").default("true");
const CREATED_AT: Column = Column::required("created_at", TS).default("now()");
const UPDATED_AT: Column = Column::required("updated_at", TS).default("now()");
const USER_ID: Column = Column::required("user_id", "text");

const fn fk_user(name: &'static str) -> Constraint {
    Constraint::new(
        name,
        "FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE",
    )
}
const fn fk_marketplace(name: &'static str) -> Constraint {
    Constraint::new(
        name,
        "FOREIGN KEY (marketplace_id) REFERENCES marketplaces(id) ON DELETE RESTRICT",
    )
}

pub const FUNCTIONS: &[Function] = &[
    Function {
        signature: "make_id(text, bigint)",
        // Builds IDs like u-01 … u-99, u-100 from a prefix and a number.
        sql: "CREATE OR REPLACE FUNCTION make_id(prefix TEXT, n BIGINT) RETURNS TEXT
              LANGUAGE sql IMMUTABLE AS $$
                  SELECT prefix || '-' || lpad(n::text, greatest(2, length(n::text)), '0')
              $$",
    },
    Function {
        signature: "set_updated_at()",
        // Keeps updated_at current on every UPDATE.
        sql: "CREATE OR REPLACE FUNCTION set_updated_at() RETURNS trigger
              LANGUAGE plpgsql AS $$
              BEGIN
                  NEW.updated_at = now();
                  RETURN NEW;
              END;
              $$",
    },
];

/// The order matters only for creating tables: a table comes after the
/// tables its foreign keys point to.
pub const TABLES: &[Table] = &[
    Table {
        name: "users",
        id_sequence: Some("users_id_seq"),
        columns: &[
            id("make_id('u', nextval('users_id_seq'))"),
            Column::required("name", "text"),
            Column::required("email", "text"),
            IS_ACTIVE,
            CREATED_AT,
            UPDATED_AT,
        ],
        primary_key: &["id"],
        constraints: &[Constraint::new(
            "users_id_check",
            r"CHECK (id ~ '^u-[0-9]{2,}$')",
        )],
        indexes: &[Index::new(
            "users_email_lower_key",
            "CREATE UNIQUE INDEX users_email_lower_key ON users (lower(email))",
        )],
        updated_at_trigger: true,
    },
    Table {
        name: "marketplaces",
        id_sequence: Some("marketplaces_id_seq"),
        columns: &[
            id("make_id('m', nextval('marketplaces_id_seq'))"),
            Column::required("code", "text"),
            Column::required("name", "text"),
            IS_ACTIVE,
            CREATED_AT,
            UPDATED_AT,
        ],
        primary_key: &["id"],
        constraints: &[
            Constraint::new("marketplaces_id_check", r"CHECK (id ~ '^m-[0-9]{2,}$')"),
            Constraint::new("marketplaces_code_key", "UNIQUE (code)"),
        ],
        indexes: &[],
        updated_at_trigger: true,
    },
    // Frappe -> Rust API secrets. Only the SHA-256 hash (32 bytes) is stored.
    Table {
        name: "credentials",
        id_sequence: Some("credentials_id_seq"),
        columns: &[
            id("make_id('c', nextval('credentials_id_seq'))"),
            USER_ID,
            Column::required("secret_hash", "bytea"),
            IS_ACTIVE,
            CREATED_AT,
            UPDATED_AT,
        ],
        primary_key: &["id"],
        constraints: &[
            Constraint::new("credentials_id_check", r"CHECK (id ~ '^c-[0-9]{2,}$')"),
            fk_user("credentials_user_id_fkey"),
            Constraint::new("credentials_secret_hash_key", "UNIQUE (secret_hash)"),
            Constraint::new(
                "credentials_secret_hash_check",
                "CHECK (octet_length(secret_hash) = 32)",
            ),
        ],
        // Only one active secret per user; old secrets stay as inactive history.
        indexes: &[Index::new(
            "credentials_one_active_per_user",
            "CREATE UNIQUE INDEX credentials_one_active_per_user ON credentials (user_id) \
             WHERE is_active",
        )],
        updated_at_trigger: true,
    },
    // Secret columns ending in _enc hold AES-256-GCM ciphertext produced by
    // the app; the encryption key never enters the database.
    Table {
        name: "amazon_cred",
        id_sequence: Some("amazon_cred_id_seq"),
        columns: &[
            id("make_id('a', nextval('amazon_cred_id_seq'))"),
            USER_ID,
            Column::required("marketplace_id", "text").default("'m-01'"),
            Column::required("seller_id", "text"),
            Column::required("region", "text"),
            Column::required("client_id", "text"),
            Column::required("client_secret_enc", "bytea"),
            Column::required("refresh_token_enc", "bytea"),
            Column::optional("access_token_enc", "bytea"),
            Column::optional("access_token_expires_at", TS),
            IS_ACTIVE,
            CREATED_AT,
            UPDATED_AT,
            // Amazon's own marketplace IDs, e.g. '{A21TJRUUN4KGV}' (India).
            Column::required("amazon_marketplace_ids", "text[]"),
        ],
        primary_key: &["id"],
        constraints: &[
            Constraint::new("amazon_cred_id_check", r"CHECK (id ~ '^a-[0-9]{2,}$')"),
            fk_user("amazon_cred_user_id_fkey"),
            fk_marketplace("amazon_cred_marketplace_id_fkey"),
            Constraint::new(
                "amazon_cred_marketplace_id_check",
                "CHECK (marketplace_id = 'm-01')",
            ),
            Constraint::new(
                "amazon_cred_region_check",
                "CHECK (region IN ('na', 'eu', 'fe'))",
            ),
            Constraint::new(
                "amazon_cred_user_marketplace_key",
                "UNIQUE (user_id, marketplace_id)",
            ),
            Constraint::new(
                "amazon_cred_seller_key",
                "UNIQUE (marketplace_id, seller_id)",
            ),
            Constraint::new(
                "amazon_cred_token_expiry_check",
                "CHECK ((access_token_enc IS NULL) = (access_token_expires_at IS NULL))",
            ),
            // No NULL elements (array_to_string would silently skip them).
            Constraint::new(
                "amazon_cred_marketplace_ids_no_nulls_check",
                "CHECK (array_position(amazon_marketplace_ids, NULL) IS NULL)",
            ),
            // At least one element, each shaped like an Amazon marketplace ID.
            Constraint::new(
                "amazon_cred_marketplace_ids_format_check",
                r"CHECK (array_to_string(amazon_marketplace_ids, ',')
                       ~ '^[A-Z0-9]{10,14}(,[A-Z0-9]{10,14})*$')",
            ),
        ],
        indexes: &[],
        updated_at_trigger: true,
    },
    Table {
        name: "flipkart_cred",
        id_sequence: Some("flipkart_cred_id_seq"),
        columns: &[
            id("make_id('f', nextval('flipkart_cred_id_seq'))"),
            USER_ID,
            Column::required("marketplace_id", "text").default("'m-02'"),
            Column::required("seller_id", "text"),
            Column::required("app_id", "text"),
            Column::required("app_secret_enc", "bytea"),
            Column::optional("access_token_enc", "bytea"),
            Column::optional("access_token_expires_at", TS),
            IS_ACTIVE,
            CREATED_AT,
            UPDATED_AT,
        ],
        primary_key: &["id"],
        constraints: &[
            Constraint::new("flipkart_cred_id_check", r"CHECK (id ~ '^f-[0-9]{2,}$')"),
            fk_user("flipkart_cred_user_id_fkey"),
            fk_marketplace("flipkart_cred_marketplace_id_fkey"),
            Constraint::new(
                "flipkart_cred_marketplace_id_check",
                "CHECK (marketplace_id = 'm-02')",
            ),
            Constraint::new(
                "flipkart_cred_user_marketplace_key",
                "UNIQUE (user_id, marketplace_id)",
            ),
            Constraint::new(
                "flipkart_cred_seller_key",
                "UNIQUE (marketplace_id, seller_id)",
            ),
            Constraint::new(
                "flipkart_cred_token_expiry_check",
                "CHECK ((access_token_enc IS NULL) = (access_token_expires_at IS NULL))",
            ),
        ],
        indexes: &[],
        updated_at_trigger: true,
    },
    // A Shopify store holds its token in one of three ways:
    //   1. OAuth (our Shopify app): a 1-hour access token and a 90-day
    //      refresh token, replaced on every refresh.
    //   2. A permanent token (shpat_...) from a legacy custom app.
    //   3. The seller's own Dev Dashboard app: client ID and secret, traded
    //      for a 24-hour token.
    Table {
        name: "shopify_cred",
        id_sequence: Some("shopify_cred_id_seq"),
        columns: &[
            id("make_id('s', nextval('shopify_cred_id_seq'))"),
            USER_ID,
            Column::required("marketplace_id", "text").default("'m-03'"),
            Column::required("shop_domain", "text"),
            Column::optional("access_token_enc", "bytea"),
            IS_ACTIVE,
            CREATED_AT,
            UPDATED_AT,
            Column::optional("client_id", "text"),
            Column::optional("client_secret_enc", "bytea"),
            Column::optional("access_token_expires_at", TS),
            Column::optional("refresh_token_enc", "bytea"),
            Column::optional("refresh_token_expires_at", TS),
            // The access scopes the store granted, e.g. 'read_orders'.
            Column::optional("scopes", "text"),
            // 'reauthorization_required': Shopify refused the refresh token;
            // the seller must connect again.
            Column::required("auth_status", "text").default("'authorized'"),
            // true: the credentials belong to the built-in mock Shopify
            // (SHOPIFY_MOCK=true), never to be sent to the real one.
            Column::required("is_mock", "boolean").default("false"),
        ],
        primary_key: &["id"],
        constraints: &[
            Constraint::new("shopify_cred_id_check", r"CHECK (id ~ '^s-[0-9]{2,}$')"),
            fk_user("shopify_cred_user_id_fkey"),
            fk_marketplace("shopify_cred_marketplace_id_fkey"),
            Constraint::new(
                "shopify_cred_marketplace_id_check",
                "CHECK (marketplace_id = 'm-03')",
            ),
            Constraint::new(
                "shopify_cred_shop_domain_check",
                r"CHECK (shop_domain ~ '^[a-z0-9][a-z0-9-]*\.myshopify\.com$')",
            ),
            Constraint::new(
                "shopify_cred_user_marketplace_key",
                "UNIQUE (user_id, marketplace_id)",
            ),
            Constraint::new(
                "shopify_cred_shop_key",
                "UNIQUE (marketplace_id, shop_domain)",
            ),
            Constraint::new(
                "shopify_cred_auth_status_check",
                "CHECK (auth_status IN ('authorized', 'reauthorization_required'))",
            ),
            // Client ID and client secret come as a pair.
            Constraint::new(
                "shopify_cred_client_pair_check",
                "CHECK ((client_id IS NULL) = (client_secret_enc IS NULL))",
            ),
            Constraint::new(
                "shopify_cred_refresh_pair_check",
                "CHECK ((refresh_token_enc IS NULL) = (refresh_token_expires_at IS NULL))",
            ),
            // An OAuth row never carries a per-store client ID.
            Constraint::new(
                "shopify_cred_oauth_check",
                "CHECK (refresh_token_enc IS NULL OR client_id IS NULL)",
            ),
            // Only a permanent token (no client ID, no refresh token) has no
            // expiry; any other access token comes with its expiry.
            Constraint::new(
                "shopify_cred_token_check",
                "CHECK (
                    CASE WHEN client_id IS NULL AND refresh_token_enc IS NULL
                         THEN access_token_enc IS NOT NULL AND access_token_expires_at IS NULL
                         ELSE (access_token_enc IS NULL) = (access_token_expires_at IS NULL)
                    END
                )",
            ),
        ],
        // The OAuth callback finds a store by its domain alone.
        indexes: &[Index::new(
            "shopify_cred_shop_domain_idx",
            "CREATE INDEX shopify_cred_shop_domain_idx ON shopify_cred (shop_domain)",
        )],
        updated_at_trigger: true,
    },
    // Shopify authorizations in progress: created when a user asks to connect
    // a store, consumed when Shopify sends the seller back. Only the SHA-256
    // hash of the `state` value is stored.
    Table {
        name: "shopify_oauth_state",
        id_sequence: None,
        columns: &[
            Column::required("state_hash", "bytea"),
            USER_ID,
            Column::required("shop_domain", "text"),
            Column::required("expires_at", TS),
            CREATED_AT,
        ],
        primary_key: &["state_hash"],
        constraints: &[
            Constraint::new(
                "shopify_oauth_state_state_hash_check",
                "CHECK (octet_length(state_hash) = 32)",
            ),
            fk_user("shopify_oauth_state_user_id_fkey"),
            Constraint::new(
                "shopify_oauth_state_shop_domain_check",
                r"CHECK (shop_domain ~ '^[a-z0-9][a-z0-9-]*\.myshopify\.com$')",
            ),
        ],
        indexes: &[Index::new(
            "shopify_oauth_state_user_idx",
            "CREATE INDEX shopify_oauth_state_user_idx ON shopify_oauth_state (user_id)",
        )],
        updated_at_trigger: false,
    },
    // Authorizations Shopify approved, waiting for the person in the browser
    // to confirm which OMS account receives the store. Shopify's code is
    // encrypted; only the hash of the confirmation token is stored.
    Table {
        name: "shopify_oauth_confirm",
        id_sequence: None,
        columns: &[
            Column::required("confirm_hash", "bytea"),
            USER_ID,
            Column::required("shop_domain", "text"),
            Column::required("code_enc", "bytea"),
            Column::required("expires_at", TS),
            CREATED_AT,
        ],
        primary_key: &["confirm_hash"],
        constraints: &[
            Constraint::new(
                "shopify_oauth_confirm_confirm_hash_check",
                "CHECK (octet_length(confirm_hash) = 32)",
            ),
            fk_user("shopify_oauth_confirm_user_id_fkey"),
            Constraint::new(
                "shopify_oauth_confirm_shop_domain_check",
                r"CHECK (shop_domain ~ '^[a-z0-9][a-z0-9-]*\.myshopify\.com$')",
            ),
        ],
        indexes: &[],
        updated_at_trigger: false,
    },
    // Every request sent to a marketplace and what came back, one row per
    // attempt, with secrets masked (see `marketplace::request_log`). Rows
    // older than MARKETPLACE_LOG_DAYS are deleted by the server.
    Table {
        name: "marketplace_request_log",
        id_sequence: Some("marketplace_request_log_id_seq"),
        columns: &[
            id("make_id('rl', nextval('marketplace_request_log_id_seq'))"),
            CREATED_AT,
            Column::required("marketplace", "text"),
            Column::optional("user_id", "text"),
            Column::optional("operation", "text"),
            Column::optional("group_id", "text"),
            Column::required("attempt", "integer"),
            Column::required("method", "text"),
            Column::required("url", "text"),
            Column::required("request_headers", "jsonb"),
            Column::optional("request_body", "text"),
            Column::optional("status", "integer"),
            Column::optional("response_headers", "jsonb"),
            Column::optional("response_body", "text"),
            Column::optional("error", "text"),
            Column::required("duration_ms", "integer"),
        ],
        primary_key: &["id"],
        constraints: &[
            Constraint::new(
                "marketplace_request_log_id_check",
                r"CHECK (id ~ '^rl-[0-9]{2,}$')",
            ),
            fk_user("marketplace_request_log_user_id_fkey"),
        ],
        indexes: &[
            Index::new(
                "marketplace_request_log_created_idx",
                "CREATE INDEX marketplace_request_log_created_idx \
                 ON marketplace_request_log (created_at)",
            ),
            Index::new(
                "marketplace_request_log_user_idx",
                "CREATE INDEX marketplace_request_log_user_idx \
                 ON marketplace_request_log (user_id, marketplace, created_at)",
            ),
            Index::new(
                "marketplace_request_log_group_idx",
                "CREATE INDEX marketplace_request_log_group_idx \
                 ON marketplace_request_log (group_id)",
            ),
        ],
        updated_at_trigger: false,
    },
];

/// Rows every database must have, written so that running them again changes
/// nothing (like Frappe fixtures). Fixed IDs, so every environment agrees.
pub const FIXTURES: &[&str] = &[
    "INSERT INTO marketplaces (id, code, name) VALUES
         ('m-01', 'amazon',   'Amazon'),
         ('m-02', 'flipkart', 'Flipkart'),
         ('m-03', 'shopify',  'Shopify')
     ON CONFLICT (id) DO NOTHING",
    // The next generated marketplace ID is m-04.
    "SELECT setval('marketplaces_id_seq', 3)
      WHERE (SELECT last_value FROM marketplaces_id_seq) < 3",
];

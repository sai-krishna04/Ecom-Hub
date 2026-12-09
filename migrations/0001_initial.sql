-- The schema as it stood when migrations became versioned files (before
-- this, `migrate` synced the database to models written in Rust). A database
-- built by that sync already looks exactly like this; `migrate` records this
-- file as applied there without running it.
--
-- Migrations are append-only: never edit a file once it has run anywhere;
-- add the next numbered file instead. sqlx records a checksum of each file
-- and refuses to start if an applied one has changed.

-- IDs like u-01 ... u-99, u-100, from a prefix and a sequence number.
CREATE FUNCTION make_id(prefix text, n bigint) RETURNS text
    LANGUAGE sql IMMUTABLE
    AS $$
                  SELECT prefix || '-' || lpad(n::text, greatest(2, length(n::text)), '0')
              $$;

-- Keeps updated_at current on every UPDATE.
CREATE FUNCTION set_updated_at() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
              BEGIN
                  NEW.updated_at = now();
                  RETURN NEW;
              END;
              $$;

CREATE SEQUENCE users_id_seq;
CREATE TABLE users (
    id text DEFAULT make_id('u', nextval('users_id_seq')) NOT NULL,
    name text NOT NULL,
    email text NOT NULL,
    is_active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT users_id_check CHECK (id ~ '^u-[0-9]{2,}$'),
    CONSTRAINT users_pkey PRIMARY KEY (id)
);
ALTER SEQUENCE users_id_seq OWNED BY users.id;
CREATE UNIQUE INDEX users_email_lower_key ON users (lower(email));
CREATE TRIGGER users_set_updated_at BEFORE UPDATE ON users
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

CREATE SEQUENCE marketplaces_id_seq;
CREATE TABLE marketplaces (
    id text DEFAULT make_id('m', nextval('marketplaces_id_seq')) NOT NULL,
    code text NOT NULL,
    name text NOT NULL,
    is_active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT marketplaces_id_check CHECK (id ~ '^m-[0-9]{2,}$'),
    CONSTRAINT marketplaces_pkey PRIMARY KEY (id),
    CONSTRAINT marketplaces_code_key UNIQUE (code)
);
ALTER SEQUENCE marketplaces_id_seq OWNED BY marketplaces.id;
CREATE TRIGGER marketplaces_set_updated_at BEFORE UPDATE ON marketplaces
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- Frappe -> Rust API secrets. Only the SHA-256 hash (32 bytes) is stored.
CREATE SEQUENCE credentials_id_seq;
CREATE TABLE credentials (
    id text DEFAULT make_id('c', nextval('credentials_id_seq')) NOT NULL,
    user_id text NOT NULL,
    secret_hash bytea NOT NULL,
    is_active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT credentials_id_check CHECK (id ~ '^c-[0-9]{2,}$'),
    CONSTRAINT credentials_secret_hash_check CHECK (octet_length(secret_hash) = 32),
    CONSTRAINT credentials_pkey PRIMARY KEY (id),
    CONSTRAINT credentials_secret_hash_key UNIQUE (secret_hash),
    CONSTRAINT credentials_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
ALTER SEQUENCE credentials_id_seq OWNED BY credentials.id;
-- Only one active secret per user; old secrets stay as inactive history.
CREATE UNIQUE INDEX credentials_one_active_per_user ON credentials (user_id) WHERE is_active;
CREATE TRIGGER credentials_set_updated_at BEFORE UPDATE ON credentials
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- Secret columns ending in _enc hold AES-256-GCM ciphertext produced by the
-- app; the encryption key never enters the database.
CREATE SEQUENCE amazon_cred_id_seq;
CREATE TABLE amazon_cred (
    id text DEFAULT make_id('a', nextval('amazon_cred_id_seq')) NOT NULL,
    user_id text NOT NULL,
    marketplace_id text DEFAULT 'm-01' NOT NULL,
    seller_id text NOT NULL,
    region text NOT NULL,
    client_id text NOT NULL,
    client_secret_enc bytea NOT NULL,
    refresh_token_enc bytea NOT NULL,
    access_token_enc bytea,
    access_token_expires_at timestamp with time zone,
    is_active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    amazon_marketplace_ids text[] NOT NULL,
    CONSTRAINT amazon_cred_id_check CHECK (id ~ '^a-[0-9]{2,}$'),
    CONSTRAINT amazon_cred_marketplace_id_check CHECK (marketplace_id = 'm-01'),
    CONSTRAINT amazon_cred_marketplace_ids_format_check CHECK (array_to_string(amazon_marketplace_ids, ',') ~ '^[A-Z0-9]{10,14}(,[A-Z0-9]{10,14})*$'),
    CONSTRAINT amazon_cred_marketplace_ids_no_nulls_check CHECK (array_position(amazon_marketplace_ids, NULL::text) IS NULL),
    CONSTRAINT amazon_cred_region_check CHECK (region = ANY (ARRAY['na', 'eu', 'fe'])),
    CONSTRAINT amazon_cred_token_expiry_check CHECK ((access_token_enc IS NULL) = (access_token_expires_at IS NULL)),
    CONSTRAINT amazon_cred_pkey PRIMARY KEY (id),
    CONSTRAINT amazon_cred_seller_key UNIQUE (marketplace_id, seller_id),
    CONSTRAINT amazon_cred_user_marketplace_key UNIQUE (user_id, marketplace_id),
    CONSTRAINT amazon_cred_marketplace_id_fkey FOREIGN KEY (marketplace_id) REFERENCES marketplaces(id) ON DELETE RESTRICT,
    CONSTRAINT amazon_cred_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
ALTER SEQUENCE amazon_cred_id_seq OWNED BY amazon_cred.id;
CREATE TRIGGER amazon_cred_set_updated_at BEFORE UPDATE ON amazon_cred
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

CREATE SEQUENCE flipkart_cred_id_seq;
CREATE TABLE flipkart_cred (
    id text DEFAULT make_id('f', nextval('flipkart_cred_id_seq')) NOT NULL,
    user_id text NOT NULL,
    marketplace_id text DEFAULT 'm-02' NOT NULL,
    seller_id text NOT NULL,
    app_id text NOT NULL,
    app_secret_enc bytea NOT NULL,
    access_token_enc bytea,
    access_token_expires_at timestamp with time zone,
    is_active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT flipkart_cred_id_check CHECK (id ~ '^f-[0-9]{2,}$'),
    CONSTRAINT flipkart_cred_marketplace_id_check CHECK (marketplace_id = 'm-02'),
    CONSTRAINT flipkart_cred_token_expiry_check CHECK ((access_token_enc IS NULL) = (access_token_expires_at IS NULL)),
    CONSTRAINT flipkart_cred_pkey PRIMARY KEY (id),
    CONSTRAINT flipkart_cred_seller_key UNIQUE (marketplace_id, seller_id),
    CONSTRAINT flipkart_cred_user_marketplace_key UNIQUE (user_id, marketplace_id),
    CONSTRAINT flipkart_cred_marketplace_id_fkey FOREIGN KEY (marketplace_id) REFERENCES marketplaces(id) ON DELETE RESTRICT,
    CONSTRAINT flipkart_cred_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
ALTER SEQUENCE flipkart_cred_id_seq OWNED BY flipkart_cred.id;
CREATE TRIGGER flipkart_cred_set_updated_at BEFORE UPDATE ON flipkart_cred
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- A Shopify store holds its token in one of three ways:
--   1. OAuth (our Shopify app): a 1-hour access token and a 90-day refresh
--      token, replaced on every refresh.
--   2. A permanent token (shpat_...) from a legacy custom app.
--   3. The seller's own Dev Dashboard app: client ID and secret, traded for
--      a 24-hour token.
CREATE SEQUENCE shopify_cred_id_seq;
CREATE TABLE shopify_cred (
    id text DEFAULT make_id('s', nextval('shopify_cred_id_seq')) NOT NULL,
    user_id text NOT NULL,
    marketplace_id text DEFAULT 'm-03' NOT NULL,
    shop_domain text NOT NULL,
    access_token_enc bytea,
    is_active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    client_id text,
    client_secret_enc bytea,
    access_token_expires_at timestamp with time zone,
    refresh_token_enc bytea,
    refresh_token_expires_at timestamp with time zone,
    scopes text,
    auth_status text DEFAULT 'authorized' NOT NULL,
    is_mock boolean DEFAULT false NOT NULL,
    CONSTRAINT shopify_cred_auth_status_check CHECK (auth_status = ANY (ARRAY['authorized', 'reauthorization_required'])),
    CONSTRAINT shopify_cred_client_pair_check CHECK ((client_id IS NULL) = (client_secret_enc IS NULL)),
    CONSTRAINT shopify_cred_id_check CHECK (id ~ '^s-[0-9]{2,}$'),
    CONSTRAINT shopify_cred_marketplace_id_check CHECK (marketplace_id = 'm-03'),
    CONSTRAINT shopify_cred_oauth_check CHECK ((refresh_token_enc IS NULL) OR (client_id IS NULL)),
    CONSTRAINT shopify_cred_refresh_pair_check CHECK ((refresh_token_enc IS NULL) = (refresh_token_expires_at IS NULL)),
    CONSTRAINT shopify_cred_shop_domain_check CHECK (shop_domain ~ '^[a-z0-9][a-z0-9-]*\.myshopify\.com$'),
    CONSTRAINT shopify_cred_token_check CHECK (
        CASE WHEN client_id IS NULL AND refresh_token_enc IS NULL
             THEN access_token_enc IS NOT NULL AND access_token_expires_at IS NULL
             ELSE (access_token_enc IS NULL) = (access_token_expires_at IS NULL)
        END),
    CONSTRAINT shopify_cred_pkey PRIMARY KEY (id),
    CONSTRAINT shopify_cred_shop_key UNIQUE (marketplace_id, shop_domain),
    CONSTRAINT shopify_cred_user_marketplace_key UNIQUE (user_id, marketplace_id),
    CONSTRAINT shopify_cred_marketplace_id_fkey FOREIGN KEY (marketplace_id) REFERENCES marketplaces(id) ON DELETE RESTRICT,
    CONSTRAINT shopify_cred_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
ALTER SEQUENCE shopify_cred_id_seq OWNED BY shopify_cred.id;
CREATE INDEX shopify_cred_shop_domain_idx ON shopify_cred (shop_domain);
CREATE TRIGGER shopify_cred_set_updated_at BEFORE UPDATE ON shopify_cred
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- Shopify authorizations in progress. Only the hash of `state` is stored.
CREATE TABLE shopify_oauth_state (
    state_hash bytea NOT NULL,
    user_id text NOT NULL,
    shop_domain text NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT shopify_oauth_state_shop_domain_check CHECK (shop_domain ~ '^[a-z0-9][a-z0-9-]*\.myshopify\.com$'),
    CONSTRAINT shopify_oauth_state_state_hash_check CHECK (octet_length(state_hash) = 32),
    CONSTRAINT shopify_oauth_state_pkey PRIMARY KEY (state_hash),
    CONSTRAINT shopify_oauth_state_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX shopify_oauth_state_user_idx ON shopify_oauth_state (user_id);

-- Approved authorizations waiting for the person in the browser to confirm.
CREATE TABLE shopify_oauth_confirm (
    confirm_hash bytea NOT NULL,
    user_id text NOT NULL,
    shop_domain text NOT NULL,
    code_enc bytea NOT NULL,
    expires_at timestamp with time zone NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT shopify_oauth_confirm_confirm_hash_check CHECK (octet_length(confirm_hash) = 32),
    CONSTRAINT shopify_oauth_confirm_shop_domain_check CHECK (shop_domain ~ '^[a-z0-9][a-z0-9-]*\.myshopify\.com$'),
    CONSTRAINT shopify_oauth_confirm_pkey PRIMARY KEY (confirm_hash),
    CONSTRAINT shopify_oauth_confirm_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);

-- Every request sent to a marketplace and what came back, one row per attempt.
CREATE SEQUENCE marketplace_request_log_id_seq;
CREATE TABLE marketplace_request_log (
    id text DEFAULT make_id('rl', nextval('marketplace_request_log_id_seq')) NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    marketplace text NOT NULL,
    user_id text,
    operation text,
    group_id text,
    attempt integer NOT NULL,
    method text NOT NULL,
    url text NOT NULL,
    request_headers jsonb NOT NULL,
    request_body text,
    status integer,
    response_headers jsonb,
    response_body text,
    error text,
    duration_ms integer NOT NULL,
    CONSTRAINT marketplace_request_log_id_check CHECK (id ~ '^rl-[0-9]{2,}$'),
    CONSTRAINT marketplace_request_log_pkey PRIMARY KEY (id),
    CONSTRAINT marketplace_request_log_user_id_fkey FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
ALTER SEQUENCE marketplace_request_log_id_seq OWNED BY marketplace_request_log.id;
CREATE INDEX marketplace_request_log_created_idx ON marketplace_request_log (created_at);
CREATE INDEX marketplace_request_log_group_idx ON marketplace_request_log (group_id);
CREATE INDEX marketplace_request_log_user_idx ON marketplace_request_log (user_id, marketplace, created_at);

-- Fixed IDs, so every environment agrees. The next generated one is m-04.
INSERT INTO marketplaces (id, code, name) VALUES
    ('m-01', 'amazon',   'Amazon'),
    ('m-02', 'flipkart', 'Flipkart'),
    ('m-03', 'shopify',  'Shopify');
SELECT setval('marketplaces_id_seq', 3);

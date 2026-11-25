-- Secret columns ending in _enc hold AES-256-GCM ciphertext produced by the
-- Rust app; the encryption key never enters the database.

-- amazon_cred -------------------------------------------------------
CREATE SEQUENCE amazon_cred_id_seq;
CREATE TABLE amazon_cred (
    id                       TEXT PRIMARY KEY DEFAULT make_id('a', nextval('amazon_cred_id_seq'))
                             CHECK (id ~ '^a-[0-9]{2,}$'),
    user_id                  TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    marketplace_id           TEXT NOT NULL DEFAULT 'm-01'
                             REFERENCES marketplaces(id) ON DELETE RESTRICT
                             CHECK (marketplace_id = 'm-01'),
    seller_id                TEXT NOT NULL,
    region                   TEXT NOT NULL CHECK (region IN ('na', 'eu', 'fe')),
    client_id                TEXT NOT NULL,
    client_secret_enc        BYTEA NOT NULL,
    refresh_token_enc        BYTEA NOT NULL,
    access_token_enc         BYTEA,
    access_token_expires_at  TIMESTAMPTZ,
    is_active                BOOLEAN NOT NULL DEFAULT true,
    created_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT amazon_cred_user_marketplace_key UNIQUE (user_id, marketplace_id),
    CONSTRAINT amazon_cred_seller_key           UNIQUE (marketplace_id, seller_id),
    CONSTRAINT amazon_cred_token_expiry_check
        CHECK ((access_token_enc IS NULL) = (access_token_expires_at IS NULL))
);
ALTER SEQUENCE amazon_cred_id_seq OWNED BY amazon_cred.id;
CREATE TRIGGER amazon_cred_set_updated_at BEFORE UPDATE ON amazon_cred
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- flipkart_cred -----------------------------------------------------
CREATE SEQUENCE flipkart_cred_id_seq;
CREATE TABLE flipkart_cred (
    id                       TEXT PRIMARY KEY DEFAULT make_id('f', nextval('flipkart_cred_id_seq'))
                             CHECK (id ~ '^f-[0-9]{2,}$'),
    user_id                  TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    marketplace_id           TEXT NOT NULL DEFAULT 'm-02'
                             REFERENCES marketplaces(id) ON DELETE RESTRICT
                             CHECK (marketplace_id = 'm-02'),
    seller_id                TEXT NOT NULL,
    app_id                   TEXT NOT NULL,
    app_secret_enc           BYTEA NOT NULL,
    access_token_enc         BYTEA,
    access_token_expires_at  TIMESTAMPTZ,
    is_active                BOOLEAN NOT NULL DEFAULT true,
    created_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT flipkart_cred_user_marketplace_key UNIQUE (user_id, marketplace_id),
    CONSTRAINT flipkart_cred_seller_key           UNIQUE (marketplace_id, seller_id),
    CONSTRAINT flipkart_cred_token_expiry_check
        CHECK ((access_token_enc IS NULL) = (access_token_expires_at IS NULL))
);
ALTER SEQUENCE flipkart_cred_id_seq OWNED BY flipkart_cred.id;
CREATE TRIGGER flipkart_cred_set_updated_at BEFORE UPDATE ON flipkart_cred
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- shopify_cred ------------------------------------------------------
CREATE SEQUENCE shopify_cred_id_seq;
CREATE TABLE shopify_cred (
    id                TEXT PRIMARY KEY DEFAULT make_id('s', nextval('shopify_cred_id_seq'))
                      CHECK (id ~ '^s-[0-9]{2,}$'),
    user_id           TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    marketplace_id    TEXT NOT NULL DEFAULT 'm-03'
                      REFERENCES marketplaces(id) ON DELETE RESTRICT
                      CHECK (marketplace_id = 'm-03'),
    shop_domain       TEXT NOT NULL
                      CHECK (shop_domain ~ '^[a-z0-9][a-z0-9-]*\.myshopify\.com$'),
    access_token_enc  BYTEA NOT NULL,
    is_active         BOOLEAN NOT NULL DEFAULT true,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT shopify_cred_user_marketplace_key UNIQUE (user_id, marketplace_id),
    CONSTRAINT shopify_cred_shop_key             UNIQUE (marketplace_id, shop_domain)
);
ALTER SEQUENCE shopify_cred_id_seq OWNED BY shopify_cred.id;
CREATE TRIGGER shopify_cred_set_updated_at BEFORE UPDATE ON shopify_cred
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

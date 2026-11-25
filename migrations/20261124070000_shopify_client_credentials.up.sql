-- Shopify now issues Admin API tokens in two ways, and both must be storable:
--
--   1. A permanent token (shpat_...) from a legacy custom app created in the
--      Shopify admin before 2026. Stored in access_token_enc; never expires.
--   2. A client ID and client secret from a Dev Dashboard app. The app trades
--      them for a token that lasts 24 hours, cached in access_token_enc with
--      its expiry.
ALTER TABLE shopify_cred
    ADD COLUMN client_id                TEXT,
    ADD COLUMN client_secret_enc        BYTEA,
    ADD COLUMN access_token_expires_at  TIMESTAMPTZ,
    ALTER COLUMN access_token_enc DROP NOT NULL,
    -- Client ID and client secret come as a pair.
    ADD CONSTRAINT shopify_cred_client_pair_check
        CHECK ((client_id IS NULL) = (client_secret_enc IS NULL)),
    -- Without a client ID (way 1) there must be a permanent token: no expiry.
    -- With a client ID (way 2) the cached token and its expiry go together.
    ADD CONSTRAINT shopify_cred_token_check
        CHECK (
            CASE WHEN client_id IS NULL
                 THEN access_token_enc IS NOT NULL AND access_token_expires_at IS NULL
                 ELSE (access_token_enc IS NULL) = (access_token_expires_at IS NULL)
            END
        );

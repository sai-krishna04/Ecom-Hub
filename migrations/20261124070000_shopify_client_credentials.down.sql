-- Rows connected with a client ID have no permanent token and cannot be kept.
DELETE FROM shopify_cred WHERE client_id IS NOT NULL;
ALTER TABLE shopify_cred
    DROP CONSTRAINT shopify_cred_token_check,
    DROP CONSTRAINT shopify_cred_client_pair_check,
    ALTER COLUMN access_token_enc SET NOT NULL,
    DROP COLUMN access_token_expires_at,
    DROP COLUMN client_secret_enc,
    DROP COLUMN client_id;

-- Organizations (companies). Seller accounts and their credentials belong to
-- an organization, not to one user: every user of the organization sees the
-- same sellers, and an organization can connect several seller accounts of
-- the same marketplace (two Amazon sellers, three Shopify stores).
--
-- Existing data: each user becomes the only member of an organization of
-- their own, which takes over that user's seller accounts. Nothing changes
-- for an existing caller.

-- The old model sync's bookkeeping; migrations are tracked by sqlx now.
DROP TABLE IF EXISTS schema_models;

CREATE SEQUENCE organizations_id_seq;
CREATE TABLE organizations (
    id text DEFAULT make_id('o', nextval('organizations_id_seq')) NOT NULL,
    name text NOT NULL,
    is_active boolean DEFAULT true NOT NULL,
    created_at timestamp with time zone DEFAULT now() NOT NULL,
    updated_at timestamp with time zone DEFAULT now() NOT NULL,
    CONSTRAINT organizations_id_check CHECK (id ~ '^o-[0-9]{2,}$'),
    CONSTRAINT organizations_name_check CHECK (btrim(name) <> ''),
    CONSTRAINT organizations_pkey PRIMARY KEY (id)
);
ALTER SEQUENCE organizations_id_seq OWNED BY organizations.id;
CREATE UNIQUE INDEX organizations_name_lower_key ON organizations (lower(name));
CREATE TRIGGER organizations_set_updated_at BEFORE UPDATE ON organizations
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- ---------------------------------------------------------------------------
-- users: each belongs to one organization
-- ---------------------------------------------------------------------------
ALTER TABLE users ADD COLUMN org_id text;

DO $$
DECLARE
    member record;
    org text;
BEGIN
    FOR member IN SELECT id, name, email FROM users ORDER BY id LOOP
        INSERT INTO organizations (name)
        VALUES (member.name || ' <' || lower(member.email) || '>')
        RETURNING id INTO org;
        UPDATE users SET org_id = org WHERE id = member.id;
    END LOOP;
END $$;

ALTER TABLE users
    ALTER COLUMN org_id SET NOT NULL,
    ADD CONSTRAINT users_org_id_fkey FOREIGN KEY (org_id)
        REFERENCES organizations(id) ON DELETE RESTRICT,
    -- For the composite foreign keys below: a row that names both a user and
    -- an organization must name the user's own organization.
    ADD CONSTRAINT users_id_org_key UNIQUE (id, org_id);
CREATE INDEX users_org_idx ON users (org_id);

-- ---------------------------------------------------------------------------
-- credentials (API secrets): the user's organization, kept in step
-- ---------------------------------------------------------------------------
ALTER TABLE credentials ADD COLUMN org_id text;
UPDATE credentials c SET org_id = u.org_id FROM users u WHERE u.id = c.user_id;
ALTER TABLE credentials
    ALTER COLUMN org_id SET NOT NULL,
    DROP CONSTRAINT credentials_user_id_fkey,
    ADD CONSTRAINT credentials_user_org_fkey FOREIGN KEY (user_id, org_id)
        REFERENCES users(id, org_id) ON DELETE CASCADE ON UPDATE CASCADE;

-- ---------------------------------------------------------------------------
-- Seller accounts: owned by the organization. `user_id` now only records who
-- connected the account, and is cleared if that user is deleted.
-- ---------------------------------------------------------------------------
ALTER TABLE amazon_cred ADD COLUMN org_id text;
UPDATE amazon_cred c SET org_id = u.org_id FROM users u WHERE u.id = c.user_id;
ALTER TABLE amazon_cred
    ALTER COLUMN org_id SET NOT NULL,
    ALTER COLUMN user_id DROP NOT NULL,
    DROP CONSTRAINT amazon_cred_user_marketplace_key,
    DROP CONSTRAINT amazon_cred_seller_key,
    DROP CONSTRAINT amazon_cred_user_id_fkey,
    ADD CONSTRAINT amazon_cred_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users(id) ON DELETE SET NULL,
    ADD CONSTRAINT amazon_cred_org_id_fkey FOREIGN KEY (org_id)
        REFERENCES organizations(id) ON DELETE CASCADE;
-- A seller account is active in at most one organization; a deactivated row
-- no longer blocks connecting it again.
CREATE UNIQUE INDEX amazon_cred_active_seller_key ON amazon_cred (marketplace_id, seller_id)
    WHERE is_active;
CREATE INDEX amazon_cred_org_idx ON amazon_cred (org_id, marketplace_id) WHERE is_active;

ALTER TABLE flipkart_cred ADD COLUMN org_id text;
UPDATE flipkart_cred c SET org_id = u.org_id FROM users u WHERE u.id = c.user_id;
ALTER TABLE flipkart_cred
    ALTER COLUMN org_id SET NOT NULL,
    ALTER COLUMN user_id DROP NOT NULL,
    DROP CONSTRAINT flipkart_cred_user_marketplace_key,
    DROP CONSTRAINT flipkart_cred_seller_key,
    DROP CONSTRAINT flipkart_cred_user_id_fkey,
    ADD CONSTRAINT flipkart_cred_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users(id) ON DELETE SET NULL,
    ADD CONSTRAINT flipkart_cred_org_id_fkey FOREIGN KEY (org_id)
        REFERENCES organizations(id) ON DELETE CASCADE;
CREATE UNIQUE INDEX flipkart_cred_active_seller_key ON flipkart_cred (marketplace_id, seller_id)
    WHERE is_active;
CREATE INDEX flipkart_cred_org_idx ON flipkart_cred (org_id, marketplace_id) WHERE is_active;

ALTER TABLE shopify_cred ADD COLUMN org_id text;
UPDATE shopify_cred c SET org_id = u.org_id FROM users u WHERE u.id = c.user_id;
ALTER TABLE shopify_cred
    ALTER COLUMN org_id SET NOT NULL,
    ALTER COLUMN user_id DROP NOT NULL,
    DROP CONSTRAINT shopify_cred_user_marketplace_key,
    DROP CONSTRAINT shopify_cred_shop_key,
    DROP CONSTRAINT shopify_cred_user_id_fkey,
    ADD CONSTRAINT shopify_cred_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users(id) ON DELETE SET NULL,
    ADD CONSTRAINT shopify_cred_org_id_fkey FOREIGN KEY (org_id)
        REFERENCES organizations(id) ON DELETE CASCADE;
CREATE UNIQUE INDEX shopify_cred_active_shop_key ON shopify_cred (marketplace_id, shop_domain)
    WHERE is_active;
CREATE INDEX shopify_cred_org_idx ON shopify_cred (org_id, marketplace_id) WHERE is_active;

-- ---------------------------------------------------------------------------
-- Shopify authorizations in progress: the organization receiving the store
-- ---------------------------------------------------------------------------
ALTER TABLE shopify_oauth_state ADD COLUMN org_id text;
UPDATE shopify_oauth_state s SET org_id = u.org_id FROM users u WHERE u.id = s.user_id;
ALTER TABLE shopify_oauth_state
    ALTER COLUMN org_id SET NOT NULL,
    DROP CONSTRAINT shopify_oauth_state_user_id_fkey,
    ADD CONSTRAINT shopify_oauth_state_user_org_fkey FOREIGN KEY (user_id, org_id)
        REFERENCES users(id, org_id) ON DELETE CASCADE ON UPDATE CASCADE;
DROP INDEX shopify_oauth_state_user_idx;
CREATE INDEX shopify_oauth_state_user_created_idx ON shopify_oauth_state (user_id, created_at DESC);
CREATE INDEX shopify_oauth_state_expires_idx ON shopify_oauth_state (expires_at);
CREATE INDEX shopify_oauth_state_shop_idx ON shopify_oauth_state (shop_domain);

ALTER TABLE shopify_oauth_confirm ADD COLUMN org_id text;
UPDATE shopify_oauth_confirm s SET org_id = u.org_id FROM users u WHERE u.id = s.user_id;
ALTER TABLE shopify_oauth_confirm
    ALTER COLUMN org_id SET NOT NULL,
    DROP CONSTRAINT shopify_oauth_confirm_user_id_fkey,
    ADD CONSTRAINT shopify_oauth_confirm_user_org_fkey FOREIGN KEY (user_id, org_id)
        REFERENCES users(id, org_id) ON DELETE CASCADE ON UPDATE CASCADE;
CREATE INDEX shopify_oauth_confirm_user_idx ON shopify_oauth_confirm (user_id);
CREATE INDEX shopify_oauth_confirm_expires_idx ON shopify_oauth_confirm (expires_at);
CREATE INDEX shopify_oauth_confirm_shop_idx ON shopify_oauth_confirm (shop_domain);

-- ---------------------------------------------------------------------------
-- Request log: kept when a user or organization is deleted (an audit trail),
-- with the reference cleared instead of the rows deleted.
-- ---------------------------------------------------------------------------
ALTER TABLE marketplace_request_log ADD COLUMN org_id text;
ALTER TABLE marketplace_request_log ADD COLUMN seller_id text;
ALTER TABLE marketplace_request_log
    DROP CONSTRAINT marketplace_request_log_user_id_fkey,
    ADD CONSTRAINT marketplace_request_log_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users(id) ON DELETE SET NULL,
    ADD CONSTRAINT marketplace_request_log_org_id_fkey FOREIGN KEY (org_id)
        REFERENCES organizations(id) ON DELETE SET NULL;
CREATE INDEX marketplace_request_log_org_idx
    ON marketplace_request_log (org_id, marketplace, created_at);

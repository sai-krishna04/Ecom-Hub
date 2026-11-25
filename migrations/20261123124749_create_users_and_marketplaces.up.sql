-- Builds IDs like u-01 … u-99, u-100 from a prefix and a sequence number.
CREATE FUNCTION make_id(prefix TEXT, n BIGINT) RETURNS TEXT
LANGUAGE sql IMMUTABLE AS $$
    SELECT prefix || '-' || lpad(n::text, greatest(2, length(n::text)), '0')
$$;

-- Keeps updated_at current on every UPDATE.
CREATE FUNCTION set_updated_at() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.updated_at = now();
    RETURN NEW;
END;
$$;

-- users -------------------------------------------------------------
CREATE SEQUENCE users_id_seq;
CREATE TABLE users (
    id          TEXT PRIMARY KEY DEFAULT make_id('u', nextval('users_id_seq'))
                CHECK (id ~ '^u-[0-9]{2,}$'),
    name        TEXT NOT NULL,
    email       TEXT NOT NULL,
    is_active   BOOLEAN NOT NULL DEFAULT true,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER SEQUENCE users_id_seq OWNED BY users.id;
CREATE UNIQUE INDEX users_email_lower_key ON users (lower(email));
CREATE TRIGGER users_set_updated_at BEFORE UPDATE ON users
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- marketplaces ------------------------------------------------------
CREATE SEQUENCE marketplaces_id_seq;
CREATE TABLE marketplaces (
    id          TEXT PRIMARY KEY DEFAULT make_id('m', nextval('marketplaces_id_seq'))
                CHECK (id ~ '^m-[0-9]{2,}$'),
    code        TEXT NOT NULL UNIQUE,
    name        TEXT NOT NULL,
    is_active   BOOLEAN NOT NULL DEFAULT true,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER SEQUENCE marketplaces_id_seq OWNED BY marketplaces.id;
CREATE TRIGGER marketplaces_set_updated_at BEFORE UPDATE ON marketplaces
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

-- Seed: fixed IDs so every environment has the same values.
INSERT INTO marketplaces (id, code, name) VALUES
    ('m-01', 'amazon',   'Amazon'),
    ('m-02', 'flipkart', 'Flipkart'),
    ('m-03', 'shopify',  'Shopify');
SELECT setval('marketplaces_id_seq', 3);  -- next generated ID is m-04

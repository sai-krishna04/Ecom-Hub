-- Frappe -> Rust API secrets. Only the SHA-256 hash (32 bytes) is stored.
CREATE SEQUENCE credentials_id_seq;
CREATE TABLE credentials (
    id           TEXT PRIMARY KEY DEFAULT make_id('c', nextval('credentials_id_seq'))
                 CHECK (id ~ '^c-[0-9]{2,}$'),
    user_id      TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    secret_hash  BYTEA NOT NULL UNIQUE CHECK (octet_length(secret_hash) = 32),
    is_active    BOOLEAN NOT NULL DEFAULT true,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER SEQUENCE credentials_id_seq OWNED BY credentials.id;
-- Only one active secret per user; old secrets stay as inactive history.
CREATE UNIQUE INDEX credentials_one_active_per_user
    ON credentials (user_id) WHERE is_active;
CREATE TRIGGER credentials_set_updated_at BEFORE UPDATE ON credentials
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();

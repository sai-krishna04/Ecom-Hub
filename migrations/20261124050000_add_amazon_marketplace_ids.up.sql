-- Amazon SP-API marketplace identifiers this seller account sells in,
-- e.g. '{A21TJRUUN4KGV}' (India) or '{ATVPDKIKX0DER,A2EUQ1WTGCTBG2}' (US, CA).
-- These are Amazon's own IDs, unrelated to our marketplaces.id (m-01).
--
-- NOT NULL without a default: every row must name its marketplaces explicitly.
-- This fails on a non-empty amazon_cred table; backfill first in that case.
ALTER TABLE amazon_cred
    ADD COLUMN amazon_marketplace_ids TEXT[] NOT NULL,
    -- No NULL elements (array_to_string below would silently skip them).
    ADD CONSTRAINT amazon_cred_marketplace_ids_no_nulls_check
        CHECK (array_position(amazon_marketplace_ids, NULL) IS NULL),
    -- At least one element, each shaped like an Amazon marketplace ID.
    -- An empty array becomes '' and fails the pattern.
    ADD CONSTRAINT amazon_cred_marketplace_ids_format_check
        CHECK (array_to_string(amazon_marketplace_ids, ',')
               ~ '^[A-Z0-9]{10,14}(,[A-Z0-9]{10,14})*$');

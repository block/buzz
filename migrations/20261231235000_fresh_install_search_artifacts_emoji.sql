-- Give fresh, empty installations full-text search for kind 45010 (NIP-AR
-- channel artifacts) and kind 30180 (custom emoji entries). Migration 0008 gave
-- empty installs the positive allowlist kind IN (0, 9, 40002, 45001, 45003),
-- which leaves both kinds with a NULL search_tsv, so artifact full-text search
-- and emoji prefix search return nothing on a database built from migrations.
-- The desired-state schema (schema/tables/public/events.sql) indexes both.
-- See block/buzz#10005.
--
-- Only an empty events table is rewritten, as in 0008, so populated databases
-- are not rewritten during relay startup. They keep their current expression
-- until an operator runs scripts/maintenance/nip_rs_search_allowlist.sql.
-- The new expression wraps the live one, so every other kind keeps the policy
-- the database already had, including the 30350 and 30179 exclusions.
--
-- Serialize the emptiness check with event writers. Reads remain available on
-- populated databases; an actually empty table upgrades briefly to ACCESS
-- EXCLUSIVE for the generated-column replacement and index build.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '5s';
LOCK TABLE events IN SHARE ROW EXCLUSIVE MODE;

DO $$
DECLARE
    existing_expression TEXT;
BEGIN
    IF NOT EXISTS (SELECT 1 FROM events LIMIT 1) THEN
        SELECT pg_get_expr(d.adbin, d.adrelid)
          INTO existing_expression
          FROM pg_attrdef d
          JOIN pg_attribute a
            ON a.attrelid = d.adrelid
           AND a.attnum = d.adnum
         WHERE d.adrelid = 'events'::regclass
           AND a.attname = 'search_tsv';

        IF existing_expression IS NULL THEN
            RAISE EXCEPTION 'events.search_tsv generated expression not found';
        END IF;

        ALTER TABLE events DROP COLUMN search_tsv;
        EXECUTE format(
            'ALTER TABLE events ADD COLUMN search_tsv TSVECTOR GENERATED ALWAYS AS (CASE WHEN kind IN (30180, 45010) THEN to_tsvector(''simple'', content) ELSE (%s) END) STORED',
            existing_expression
        );
        CREATE INDEX idx_events_search_tsv ON events USING GIN (search_tsv);
    END IF;
END $$;

-- Search index generations: which physical OpenSearch index each generation
-- of the message index is, and whether it is the one searches read; see
-- schema/tables/public/search_index_generations.sql. A new, empty,
-- deployment-global table, and a nullable column on search_backfill that
-- older relays never write. It locks no existing object for long.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

CREATE TABLE search_index_generations (
    generation       BIGINT PRIMARY KEY CHECK (generation > 0),
    index_name       TEXT NOT NULL UNIQUE,
    write_alias      TEXT NOT NULL UNIQUE,
    mapping_version  INTEGER NOT NULL CHECK (mapping_version > 0),
    state            TEXT NOT NULL
        CHECK (state IN ('building', 'active', 'retiring', 'retired')),
    registered_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    index_created_at TIMESTAMPTZ,
    retired_at       TIMESTAMPTZ
);
CREATE UNIQUE INDEX search_index_generations_one_per_state
    ON search_index_generations (state)
    WHERE state IN ('building', 'active');

INSERT INTO _operator_global_tables (table_name, reason) VALUES
    ('search_index_generations', 'which physical search index serves the whole deployment; describes the search cluster, never tenant data');

ALTER TABLE search_backfill
    ADD COLUMN IF NOT EXISTS generation BIGINT;

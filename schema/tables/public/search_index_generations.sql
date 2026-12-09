-- ── Search index generations ─────────────────────────────────────────────────
-- One row per physical OpenSearch index the message index has been built
-- into. Relays read the `active` row to know which index to search and write
-- by name; the indexer completes an outbox row only when the bulk item names
-- that index. Each generation has its own write alias, never reused, so a
-- write can never be routed to an index deleted earlier under the same
-- alias. `building` is a replacement being filled while `active` serves,
-- `retiring` one replaced but possibly still searched, `retired` one whose
-- index is gone. At most one row is `building` and one `active`.
-- `index_created_at` is when the index was created (or adopted), on the
-- Postgres clock; NULL until then. `promoted_at` is when a `building`
-- generation was promoted to `active`, on the Postgres clock; NULL for
-- generations that were not promoted. Deployment-global: no community_id.

CREATE TABLE search_index_generations (
    generation       BIGINT PRIMARY KEY CHECK (generation > 0),
    index_name       TEXT NOT NULL UNIQUE,
    write_alias      TEXT NOT NULL UNIQUE,
    mapping_version  INTEGER NOT NULL CHECK (mapping_version > 0),
    state            TEXT NOT NULL
        CHECK (state IN ('building', 'active', 'retiring', 'retired')),
    registered_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    index_created_at TIMESTAMPTZ,
    promoted_at      TIMESTAMPTZ,
    retired_at       TIMESTAMPTZ
);
CREATE UNIQUE INDEX search_index_generations_one_per_state
    ON search_index_generations (state)
    WHERE state IN ('building', 'active');

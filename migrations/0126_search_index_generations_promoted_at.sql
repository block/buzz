-- Record when a `building` generation is promoted to `active` so
-- `buzz-admin search-index retire` can enforce the post-promote drain window
-- (CACHE_AGE + REQUEST_TIMEOUT + buffer = 65s) on the Postgres clock before
-- deleting the replaced (`retiring`) index; see
-- schema/tables/public/search_index_generations.sql.
-- Expand-only: nullable column on a tiny deployment-global table; older
-- relays ignore it.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE search_index_generations
    ADD COLUMN IF NOT EXISTS promoted_at TIMESTAMPTZ;

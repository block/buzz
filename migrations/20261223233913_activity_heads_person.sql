-- The newest attention-earning message in a channel or thread written by a
-- person (an author without users.agent_owner_pubkey), for /buzz/v1's
-- unread_from_person field (see docs/buzz-v1-activity.md).
-- Expand only: nullable columns with no default and no CHECK, so neither
-- table is rewritten and no existing row is validated under ACCESS EXCLUSIVE
-- (docs/database.md Rules 5 and 6). No trigger, function, foreign key,
-- index or backfill. The previous release never reads or writes these
-- columns.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channel_heads
    ADD COLUMN person_id BYTEA,
    ADD COLUMN person_created_at TIMESTAMPTZ,
    ADD COLUMN person_received_at TIMESTAMPTZ,
    ADD COLUMN person_known_from TIMESTAMPTZ,
    ADD COLUMN person_checked_at TIMESTAMPTZ;

ALTER TABLE thread_heads
    ADD COLUMN person_id BYTEA,
    ADD COLUMN person_created_at TIMESTAMPTZ,
    ADD COLUMN person_received_at TIMESTAMPTZ,
    ADD COLUMN person_known_from TIMESTAMPTZ,
    ADD COLUMN person_checked_at TIMESTAMPTZ;

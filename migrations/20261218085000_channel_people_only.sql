-- Reserve storage for the people-only channel policy. The constant default
-- preserves agent access for existing channels and inserts from older relays.
-- Only a relay that enforces the policy on every channel surface may set it.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE channels
    ADD COLUMN people_only BOOLEAN NOT NULL DEFAULT FALSE;

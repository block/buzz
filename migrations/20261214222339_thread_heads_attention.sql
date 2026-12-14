-- A thread row keeps the newest reply that earns a person's attention, beside
-- the newest reply of any kind, so a thread's unread follows it without a
-- lookup over the thread's replies. See docs/buzz-v1-activity.md.
-- Four nullable columns that older relays never write or read, with no
-- default and no CHECK (docs/database.md Rule 6: a CHECK scans the table under
-- ACCESS EXCLUSIVE). The writers keep them to 32-byte ids. A row older than
-- this migration has them NULL; the read then follows the newest reply while it
-- earns attention, and a rebuild or the next such reply fills them.
-- Metadata-only change: it locks the table only for the catalog update.
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

ALTER TABLE thread_heads
    ADD COLUMN attention_at TIMESTAMPTZ,
    ADD COLUMN attention_id BYTEA,
    ADD COLUMN attention_created_at TIMESTAMPTZ,
    ADD COLUMN attention_pubkey BYTEA;

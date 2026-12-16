-- Contract step (docs/database.md Rule 5): drop relay_admin_outbox, the
-- delivery queue for admin action artifacts and notices (migration 0036).
-- Deliveries are items of the generic `outbox` table, kind `relay_admin`,
-- queued in the transaction that finalizes an action.
--
-- Why this is safe:
--   * Nothing reads or writes the table. The release that queues every
--     delivery in the generic outbox and runs only its worker is the required
--     stop: every relay pod, job and rollback target must run a build with
--     it, or later, before this migration. A relay older than it queues its
--     deliveries in relay_admin_outbox, and no worker of a newer build
--     delivers them.
--   * Rows still `pending` are discarded with the table and their
--     notifications are never sent. Before this migration, check that
--     `SELECT count(*) FROM relay_admin_outbox WHERE state = 'pending'`
--     returns 0, or accept the loss. Delivered and failed rows have no
--     reader. The enforcement itself is recorded in relay_admin_actions,
--     which stays.
--   * No foreign key references or starts at the table: 0102 dropped the one
--     to relay_admin_actions. No other object depends on it. The drop uses
--     neither CASCADE nor a row check: an unexpected dependent fails the
--     migration instead of being dropped with the table.
--   * The table's `_operator_global_tables` row stays. A migration may not
--     delete rows (Rule 3), and only the static lint reads the registry.
--
-- The drop takes ACCESS EXCLUSIVE on the table. The budgets end the attempt
-- before the 1s deadlock_timeout, so this transaction fails instead of
-- queueing behind a query. Retry on failure. Deployments that apply schema out
-- of band apply this file in its own transaction.
SET LOCAL lock_timeout = '300ms';
SET LOCAL statement_timeout = '800ms';

DROP TABLE IF EXISTS relay_admin_outbox;

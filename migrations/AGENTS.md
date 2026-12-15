# Schema changes: read first

Before changing anything in this directory, read
[docs/database.md](../docs/database.md). In short:

- Add no triggers, functions, procedures, rules, or foreign keys. There are no
  exceptions, including the community write-fence attachment.
- Put no data backfills in migrations: no `UPDATE`, `INSERT`, or `DELETE` over
  existing rows. Use the backfill framework in
  [docs/data-backfills.md](../docs/data-backfills.md), or, until it ships, a
  reviewed one-off script in `scripts/maintenance/`. CI rejects row writes
  in migrations; constant seed rows (`INSERT … VALUES`) are allowed.
- Make each change in every schema location: `migrations/`,
  `schema/tables/public/`, the `schema/` manifest and sibling directories,
  `scripts/reconcile-schema-after-pgschema.sql` where it applies, and, for
  existing `push_gateway_*` tables, `crates/buzz-push-gateway/migrations/`.
  Do not add new gateway tables here.
- Name every new migration with a 14-digit UTC timestamp prefix (from
  `20260101000000` through current UTC time + 1 day) and lowercase `snake_case`
  description (`YYYYMMDDHHMMSS_<name>.sql`); run `just new-migration <name>` to
  generate one with `SET LOCAL lock_timeout`. Sequential numbering (`0001`–`0126`)
  is frozen, and `just migration-lint` rejects new sequential numbers, invalid or
  future timestamps (more than 1 day ahead of current UTC time), and duplicate
  versions.
- Never edit a merged migration. Fix forward.
- Give every new table in `schema/tables/public/` an entry in `TABLE_POLICIES`
  (`crates/buzz-db/src/store/user_deletion/table_registry.rs`) in the same
  change: say which user-deletion stages clean it, or why none does. A unit
  test fails until the entry exists.
- Adding a `community_id` table has its own checklist in that document. A
  tenant-owned one is fenced by application admission, never a trigger.
- Keep every migration safe for the relay that is currently deployed, whether
  migrations run at startup or out of band. Ship in this order: new schema,
  then new code, then backfill, then constraints and cleanup. A contract
  migration fails closed if its backfill has not run, and its release notes
  name the writer release that upgrades must not skip.
- Build a missing index inline under the lock and statement budgets, as
  `0049` does. Never refuse a table only because it has rows: that crash-loops
  every auto-migrating deployment with data, however small.

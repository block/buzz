# Database: target architecture and schema-change rules

This document states where the Buzz PostgreSQL database is going and the rules
every schema or data change must follow on the way there. Read it before
changing anything under `migrations/`, `schema/`,
`scripts/reconcile-schema-after-pgschema.sql`, or a `buzz-db` query whose
behavior depends on schema shape.

The key words **MUST**, **MUST NOT**, **SHOULD**, and **MAY** are to be
interpreted as described in BCP 14 when they appear in all capitals.

## Target architecture

PostgreSQL stores data. The application owns behavior.

| Concern | Today | Target |
|---|---|---|
| Schema source of truth | Two parallel sources: ordered sqlx migrations in `migrations/` and the desired-state manifest in `schema/` | The declarative desired state in `schema/tables/public/` is the source of truth. Deployments that apply schema out of band plan each change from it, with the tool of their choice. `migrations/` stays, because auto-migration stays supported (next row). Each app owns its own migrations and declarative schema: the relay's copies of the push gateway's tables are debt to remove (Rule 4). |
| Who applies DDL | Startup migrations when `BUZZ_AUTO_MIGRATE` is on (binary default off, Helm chart default on), `buzz-admin migrate`, the push gateway's pre-upgrade Helm Job, and partition creation at relay startup and on a schedule | Both modes stay supported. Deployments at scale, including Block's hosted deployment, apply schema changes out of band through a reviewed workflow before deploying, and their serving relay runs no DDL. Smaller and self-hosted deployments MAY keep auto-migration on. Still open: how the two modes share one schema source, how auto-migration orders a release whose expand, backfill, and contract steps arrive in one upgrade, and how an operator recovers after a contract migration fails at boot (Rule 5). Monthly partition creation is planned to move out of the relay. Changes to the partitioned `events` table are outside the out-of-band envelope (Rule 6): attaching a partition to a live parent and building an index on a partitioned parent need their own reviewed procedure. |
| Integrity between tables | None in the database (migrations `0102`-`0104` dropped the last foreign keys) | None in the database. The owning application transaction checks references and performs deletes explicitly. |
| Guards and follow-up writes | None in the database. Earlier migrations dropped the last triggers and functions | None in the database. Guards run in the owning writer's transaction; follow-up work is recorded in the same transaction and processed as durable, retryable application work. |
| Data repair | Some historical repair embedded in migrations | Backfill definitions in application code, run by the durable framework in [data-backfills.md](data-backfills.md). |
| Rollout | Effectively schema and code together | Expand, then deploy, then backfill, then contract. Each step is applied and verified on its own. |

The directories in `schema/` other than `tables/` hold objects that out-of-band
apply cannot manage. They are expected to shrink toward zero. A change that
adds to them moves away from the target.

### Why

- **Out-of-band apply needs plain tables.** Applying changes online from a
  declarative source works only for plain tables and indexes: no foreign keys,
  and no triggers, comments, non-default relation options, or partitioning on
  the tables it manages. It does not drop tables, and it applies only
  `CREATE TABLE`, `CREATE INDEX`, and bounded `ALTER TABLE` statements. Every
  new trigger, function, or foreign key is another object that must be removed
  before the schema can be applied this way.
- **At scale, startup should not change the schema.** A relay that migrates at
  boot can hold locks on hot tables during a rolling deploy. A relay that
  starts against an already-compatible schema cannot. Auto-migration stays
  supported for deployments where that risk is acceptable, so every change
  must be safe in both modes (Rule 5).
- **Behavior in the database is hard to see, test, and roll back.** Rust
  owns the rest of the write path. Logic split between Rust and PL/pgSQL is
  logic with two owners.
- **Migrations are not a job runner.** A data rewrite inside a migration runs
  unbounded, in one transaction, while holding locks, with no checkpoint, pause,
  or recovery. The backfill framework exists to provide those properties.

The move to declarative, out-of-band schema changes is in progress. The last
triggers, functions, and foreign keys are already dropped. Rules 1 and 2 keep
new ones out, and CI enforces both.

### Control-plane store

Operator-global tables (the ones registered in `_operator_global_tables`) are
moving behind one `buzz_db::ControlPlane` handle, so they can later sit in
their own database while tenant data shards. Today the handle shares the
relay's writer pool: it is the same database, with no new configuration. A
`ControlPlane` method takes no `Scope`, because every call on it works across
communities by design.

A table that has moved MUST be named only by its owner file in
`crates/buzz-db/src/store/`. Tenant code that still reads or writes it is a
cross-store call; `crates/buzz-db/tests/control_plane_source.rs` lists those
places by function or const and by number of references, and a new entry needs
a reason a reviewer accepts. The test reads string literals, `include_str!`
files and paths, so SQL kept in its own file counts. Moved so far:
`relay_operators` and `relay_operator_audit` (the operator roster),
`operator_listener_pubkeys` and `operator_listener_outbox` (operator-listener
registrations and deliveries), and `storage_accounting_snapshots` and
`storage_taxonomy_sweeps` (the storage-accounting handoff and the taxonomy
sweep record). The storage-accounting worker's leader lock is a session
advisory lock on its own connection, so it stays with the other leader locks
on `Db`, not on `ControlPlane`.

One cross-store write remains by design for now: an event insert enqueues its
operator-listener deliveries in the same tenant transaction as the event
(`operator_listener::enqueue_mentions_in_transaction`). The guard test pins its
two callers.

Also moved: the NIP-FI replay and disconnect store (`nip_fi_command_replays`,
`nip_fi_disconnects`), the community issuer bindings
(`community_nip_fi_issuers`), the policy-change receipts
(`community_auth_upgrades`), the admin-action state (`relay_admin_actions`),
and `product_feedback`. Only their fleet-keyed calls are `ControlPlane`
methods: replay claims and pruning, binding reads and the bulk bind, receipt
lookup, action leases and recovery, and the operator report and feedback reads.
A writer that changes one of these rows together with a community's rows in one
transaction stays on `Db` as a known cross-scope write: the per-community
issuer bind and unbind, the community-creation issuer insert, the policy change
that writes a receipt with the community row, and the report claim, finalize,
cancel, reopen and enforcement steps that write an action with moderation or
membership rows.

## Rules for changes now

These rules apply to every change, starting now, including changes that touch
only one table.

### 1. No new triggers or functions

A change MUST NOT add `CREATE TRIGGER`, `CREATE FUNCTION`, `CREATE PROCEDURE`,
or `CREATE RULE`. It MUST NOT widen what an existing trigger or function
does; this document treats any edit to an existing function's body, other
than dropping or narrowing it, as widening. Put the behavior in the Rust
transaction that owns the write:

- **Validation or guards:** check inside the writer's transaction before
  committing. Tenant writes go through community admission, described below.
- **Follow-up writes** (counters, queues, materialized state): write them in the
  same transaction, or record a durable work item atomically with the
  originating write and process it idempotently.
- **Derived values:** compute them in the application.

Dropping or narrowing an existing trigger or function is welcome. Follow the
retirement sequence below.

**Enforcement.** `just migration-lint` (crate `crates/buzz-migration-lint`)
fails CI when a relay migration (`migrations/`) numbered after `0104` contains `CREATE FUNCTION`,
`CREATE PROCEDURE`, `CREATE TRIGGER`, `CREATE RULE` (each with or without
`OR REPLACE`), `CREATE CONSTRAINT TRIGGER`, `CREATE EVENT TRIGGER`,
`REFERENCES`, or `FOREIGN KEY`. It names the file and line. Comments, quoted
identifiers, and string values are skipped; a string passed to `EXECUTE` or
`format(` is checked as SQL. The lint applies the same check to push gateway
migrations (`crates/buzz-push-gateway/migrations/`) numbered after `0008`,
which dropped the gateway's last foreign key, and to every file under the
relay's `schema/` and the gateway's `schema/`.
`admin_schema_parity_between_desired_state_and_migrations` stays the
live-catalog backstop: it asserts that both bootstrap paths leave no trigger,
function, rule, or foreign key.

**No exception for the community write fence.** Migration 0090 dropped the
universal fence triggers and their helper functions; a new table MUST NOT bring
a fence trigger back. Writers of a new tenant-owned table MUST be
fenced in the application instead, by community admission. New serving work,
including fleet sweeps (one community at a time), is admitted by
`DeletionStore::guard_transaction`, which takes the shared community deletion
lock and refuses a community that is not `active`. Most writers open their
transaction with `begin_community_write_transaction` or one of its variants
(`crates/buzz-db/src/runtime/mod.rs`), which returns a `CommunityTx`
(`crates/buzz-db/src/runtime/community_tx.rs`). One exception is deliberate:
a write that finishes under an already-admitted serving lease
(`insert_event_with_serving_write_guard`, through
`CommunityTx::admit_with_serving_lease`) is checked by
`guard_transaction_with_serving_lease`, which lets that exact unexpired lease
complete while the community is `quiescing`. Keep it.

A `CommunityTx` records the `WriteScope` it was admitted for: one channel, one
user, the community's home, or the whole community. `WriteScope` has no fleet
or channel-list variant, so a write transaction always names one community.
Event writes open with the scope of the event they write: its channel, or
the home for an event with no channel. Writers that have not moved to a
narrower scope yet record `WriteScope::Community`: the transaction may write
any channel. Admission is still enforced by community.

Helpers that take `&mut CommunityTx` reject a raw transaction at compile time,
but crate code can still bypass the type, and no table has a database fence
backstop (ARCHITECTURE.md § *Supported Writer Contract*). Every serving writer
of a tenant table goes through admission.

**New tenant-owned tables use application admission.** Startup and deletion validation
no longer require a fence on any table; they pass with every universal fence
object dropped (`migration_schema_fence_objects_are_optional_for_serving_and_deletion`
in `crates/buzz-db/src/store/deletion.rs`). Deletion deletes the tables it
lists and skips a `community_id` table that no list names, so a migration can
add a table before the release that writes it. A CI test,
`deletion_catalog_lists_every_tenant_table` (and its `migration_schema_`
twin) in the same file, fails a PR whose schema has a `community_id` table
that the deletion lists do not name. Deletion fails only when a listed table
is missing (`community deletion catalog drift (missing=…, unknown=…)`).

A feature may add a tenant-owned `community_id` table when it follows the
checklist below. Do not add a trigger, or an entry in `EXCLUDED_SCOPED_TABLES`
(`crates/buzz-db/src/store/deletion.rs`) for a table the community owns.

#### Checklist: adding a tenant-owned `community_id` table

All in the PR that adds the table:

- [ ] Every writer of the table goes through community admission
      (`begin_community_write_transaction` or another constructor that returns
      `CommunityTx`). Nothing writes the table outside it.
- [ ] No fence trigger in the migration.
- [ ] The table in `EXPECTED_SCOPED_TABLES` (`crates/buzz-db/src/store/deletion.rs`).
- [ ] The table in `PURGE_SCOPED_TABLES` in the same file, ordered child
      before parent. A table missing here keeps its rows after the purge, and
      deletion verification fails closed. `purge_list_matches_expected_tables`
      checks the two lists match.
- [ ] A Postgres-gated test showing that a write to the table is refused once
      deletion of its community has started, and that the purge removes its
      rows.
- [ ] A run of the Postgres-gated migration-mode tests (see
      [crates/buzz-db/TESTING.md](../crates/buzz-db/TESTING.md)). Most tests
      use desired state, which builds the catalog differently.

Roll out in this order. A deletion executor that runs an older release skips
the table and leaves its rows, and a release before skip support blocks every
request until it is upgraded.

1. Apply the migration before or with the release that lists the table.
2. Before any writer of the table ships, run a release that lists the table on
   every deletion executor that can run, including a drain job pinned to its
   own image. Or suspend the executors and wait until no run is in flight.
3. Then ship the writers.
4. Check it: write one row with the new writer, complete a deletion of that
   community with the upgraded executor, and confirm the row is gone.

The same rule applies on rollback while the table has rows: every executor
that can run must list the table. To keep a rollback target able to delete
the rows, first ship a release that lists the table in
`PENDING_SCOPED_TABLES`; that release purges the table when it exists.

An approved deletion binds the structural catalog frozen in its inventory. The
executor refuses, before fencing, an approval whose frozen tables are no longer
all live (except `DROPPED_SCOPED_TABLES`, below). A table that joins the
catalog after approval is accepted when the executor's binary purges and
verifies it (`EXPECTED_SCOPED_TABLES` or `PENDING_SCOPED_TABLES`), so an
approval made before a migration, or by a release that did not list the
table, still executes and purges the new table's rows. A table no list names
is not in the live catalog, so it is skipped, not drift. The frozen manifest
and digest are never rewritten.

#### Retiring a tenant-owned table

Retiring takes two releases, each deployed to every relay, deletion executor
and operator CLI before the next starts.

1. **Code removal.** Remove every reader and writer of the table, and move it
   from `EXPECTED_SCOPED_TABLES` and `PURGE_SCOPED_TABLES`
   (`crates/buzz-db/src/store/deletion.rs`) to a retiring list. The catalog,
   the purge and verification treat that list as they treat
   `PENDING_SCOPED_TABLES`: each table is accepted present or absent, its rows
   are deleted and verified only while it exists, and it is purged ahead of
   `PURGE_SCOPED_TABLES`. Community deletion then works on either side of the
   drop, in a mixed fleet and after a rollback to a release that has this
   list. The list
   (`RETIRING_SCOPED_TABLES`) exists only between the two releases: the
   code-removal PR adds it and the drop PR removes it.
2. **Drop migration.** Ship the drop with its schema removal (Rule 4). In the
   same PR, remove the table from the retiring list and add it to
   `DROPPED_SCOPED_TABLES`. No list names the table now. Deployments apply
   migrations before code, so no database has it at this version; if one
   does, the exact catalog check reports it and deletion skips it like any
   other unlisted table.
   `DROPPED_SCOPED_TABLES` has one use: a request approved before the drop
   froze an inventory that lists the table, and `validate_approved_schema`
   (`crates/buzz-deletion/src/lib.rs`) accepts that it is gone, and nothing
   else. Remove the entry once no approval from before the drop can remain.
   The required stop and the rollback target are the same release: one that
   contains the code removal and every migration before the drop. The
   code-removal release alone is not enough when later migrations added
   tables its catalog does not accept. That release does not know the drop
   migration's version, so run it with auto-migration off once the drop has
   applied.

Migration `20261209173346` dropped `delivery_log` and `subscriptions` this way, after
#9746 removed their code. It discards any rows in them, including rows the
legacy cutover script copied in; export those before `20261209173346` if you need them.
Deployments that apply `schema/` with pgschema apply `20261209173346` first.

#### Checklist: adding a provenance-only table

A table whose `community_id` only records which community a row came from, and
whose rows must stay writable while that community is being deleted, is not
owned by that community and is not fenced. The existing ones (the deletion
control plane, `product_feedback`, `rate_limit_violations`, and
`operator_listener_outbox`) predate this rule and are listed in
`EXCLUDED_SCOPED_TABLES`. A new one MUST name its column something other than
`community_id`, as `relay_admin_actions.report_community_id` does, so the
catalog does not treat the table as scoped. Do not grow the exclusion list for
a new table. Renaming the
column also removes the table from every automatic deletion surface, so rows
that name a deleted community survive deletion and no check fails, unless the
PR follows this checklist. All in the same PR:

- [ ] Register it as operator-global in all three places: the
      `_operator_global_tables` seed row in the migration, `schema/seeds/`, and
      the hard-coded name list in `operator_global_tables()`
      (`crates/buzz-migration-lint/src/rules.rs`). The lint ignores a registry
      row whose name is not on that list, and without registration the
      `community_id NOT NULL` and key-leads-with-`community_id` lints fail.
- [ ] Choose and implement its community-deletion disposition in
      `crates/buzz-db/src/store/deletion.rs`:
  - **sever:** add the table, its provenance column and the `SET` clause
    that clears it to `PROVENANCE_TABLES`, so `purge_postgres` sets that
    column to `NULL` and checks that no row still names the community, as it
    does for `product_feedback` and `rate_limit_violations`;
  - **delete and verify:** add it to `RELAY_ADMIN_TABLES` with a predicate,
    as the `relay_admin_*` tables are; or
  - **retain on purpose:** add no deletion code, and state the reason in a
    comment beside the table's migration and in the PR, as
    `operator_listener_outbox` is retained. No check enforces this choice.
- [ ] A Postgres-gated deletion test that seeds a row for the target community
      and asserts the chosen disposition. For delete and verify, call
      `purge_postgres` and `verify_postgres_logically_deleted`, following
      `purge_postgres_succeeds_with_relay_admin_action_rows`. For sever, call
      `purge_postgres` and assert the column is `NULL`. This is new coverage:
      no existing test drives the sever path through `purge_postgres`.

A `DO` block in a migration is not a persisted function. It MAY guard
idempotent DDL, as migration `0049` does, or make a contract migration refuse
to run (Rule 5). It MUST NOT be used to run data repair.

### 2. No foreign keys

A change MUST NOT add `REFERENCES` or `FOREIGN KEY`, including in a new table.
For a new reference:

- Store the referenced key, led by `community_id` for tenant-scoped data.
- Check that the referenced row exists, in the same community, inside the
  writing transaction. Lock it or otherwise serialize against a concurrent
  delete when a dangling reference would be unsafe.
- Delete or detach dependent rows explicitly in the transaction that deletes
  the parent. Community deletion MUST cover the new table; see the checklist
  under Rule 1.
- Make readers tolerate a missing parent. Without a database constraint, a
  dangling row is possible after an unsupported write, and readers MUST NOT
  panic or leak data across communities when they meet one.

Removing an existing foreign key requires its replacement checks and explicit
deletes to ship first, then the constraint drop as a separate contract step.

### 3. Backfills are not migrations

A migration MUST contain schema changes only. It MUST NOT `UPDATE`, `INSERT`,
or `DELETE` existing rows, and MUST NOT scan or rewrite a large table while
holding a write-blocking lock. Scans that do not block writes, such as
`VALIDATE CONSTRAINT` or a concurrent index build, are allowed, as is a plain
`CREATE INDEX` under Rule 6's lock and statement budgets (Rule 6).

- Historical data repair MUST be a backfill definition that conforms to
  [data-backfills.md](data-backfills.md): stable ID, finite upper bound,
  bounded batches, atomic mutation plus checkpoint, and validation.
- **Until the backfill framework ships**, a repair MAY instead be a one-off
  SQL script in `scripts/maintenance/`, reviewed in its own PR and run by an
  operator. The script MUST be idempotent and safe to rerun, MUST work in
  bounded batches that each commit on their own, and MUST end with a
  validation query whose expected result the PR states. Commit per batch
  from a top-level `DO` block with `COMMIT` (outside any `BEGIN`) or from a
  psql or shell loop; never with `CREATE FUNCTION` or `CREATE PROCEDURE`,
  even a temporary one. Once the framework ships, new repairs MUST use it.
  One exception: a repair MAY still be such a script when proving it needs a
  read of the whole table that cannot finish within the framework's validation
  timeout on a large deployment. The PR MUST say so and how it was checked.
- A repair script MUST respect community deletion, as
  [ARCHITECTURE.md](../ARCHITECTURE.md) § *Supported Writer Contract*
  requires of operator maintenance. Each batch MUST take
  `pg_advisory_xact_lock_shared(hashtextextended('buzz-community-deletion:' || <community>::text, 0))`
  for every community it touches (the key `deletion::community_deletion_lock_key`
  builds). After taking the lock, in the same
  transaction, it MUST read the community's state and touch only rows whose
  community has `deletion_state = 'active'` and `deleted_at IS NULL`, as
  `DeletionStore::guard_transaction` does. Selecting active communities
  before taking the lock races with deletion.
- A repair script that writes a channel-bearing `events` row older than the
  floor (inserting one, moving `created_at` backward, or setting `channel_id`
  on an old row) is outside the replica-floor proof: only the relay's
  app-side floor check (`replica_fence::guard_event_created_at_floor`)
  enforces the floor, and an operator session runs none of it, so nothing
  in the database stops the write. Its PR MUST document a
  reviewed procedure that keeps replica routing closed from before the first
  batch until its WAL has replayed on every replica.
- A script MUST NOT disable triggers or set `session_replication_role`.
- The normal write path that maintains the new invariant MUST be fully rolled
  out, with old writers drained, before the backfill starts. The backfill spec
  explains why and what breaks otherwise.
- Constant seed rows that a new table or registry needs, such as an
  `_operator_global_tables` entry, are schema, not backfill. They MAY ship in a
  migration and MUST also appear in `schema/seeds/`. A seed row the running
  relay reads (today only `replica_heartbeat`) MUST also be converged and
  asserted in `scripts/reconcile-schema-after-pgschema.sql`. Rows read only by
  the static lint, such as `_operator_global_tables`, do not go there.

**Enforcement.** `just migration-lint` (crate `crates/buzz-migration-lint`)
fails CI when a relay migration (`migrations/`) numbered after `0055` contains
`UPDATE … SET`
(including `ON CONFLICT DO UPDATE`),
`DELETE FROM`, `MERGE INTO`, `TRUNCATE`, an `INSERT` whose rows are not a
`VALUES` list of constants or `DEFAULT VALUES`, `CREATE TABLE … AS`, a
top-level `SELECT … INTO`, or `CREATE MATERIALIZED VIEW`. It names the file
and line, and reads SQL the way the Rule 1 check does. Constant seed rows
(`INSERT … VALUES`) and PL/pgSQL `SELECT … INTO` a variable in a `DO` block
pass. Community
deletion relies on this rule: it skips a tenant table its release does not
list, because only application code can fill a new table.

### 4. Change every schema location

Until the declarative schema is the only source, one logical change spans
several files. A PR that changes the schema MUST update all of these that
apply:

| Location | What goes there |
|---|---|
| `migrations/YYYYMMDDHHMMSS_<name>.sql` | The forward migration for existing databases. Legacy sequential migrations (`0001`–`0126` for the relay, `0001`–`0009` for the push gateway, `0001`–`0002` for the webhook gateway) stay frozen with no gaps or duplicates; every new migration MUST use a 14-digit UTC timestamp prefix (from `20260101000000` through current UTC time + 1 day) and lowercase `snake_case` description (`just new-migration <name>`). SQLx stores `_sqlx_migrations.version` as `BIGINT` and tracks applied versions as a set, so non-conflicting PRs merge and apply cleanly without renumbering even if an earlier-timestamped PR lands after a later one. Production applies migrations in merge/deploy order whereas fresh databases and CI apply them in timestamp order; if `main` gained a later-timestamped migration while your PR was open that touches the same tables or columns (or if your migration depends on another pending migration), regenerate your timestamp before merging so CI and production execute in the same order. `just migration-lint` enforces the frozen sequential prefix, valid UTC timestamp format (at most 1 day ahead of current UTC time), and version uniqueness within each migration directory. Never edit a merged migration: its checksum changes, and relays that run the migrator fail with sqlx `VersionMismatch`. Fix forward in a new migration. |
| `schema/tables/public/<table>.sql` | The table's final `CREATE TABLE` and its `CREATE INDEX` statements, one table per file. This is the declarative schema source. |
| `schema/schema.sql` | An `\i` line for each new file, after the tables it depends on. |
| `schema/types/`, `schema/sequences/`, `schema/partitions/`, `schema/seeds/` | The matching non-table objects. The layout lint permits nothing else here. `schema/` has no `functions/` or `triggers/` directory, and Rule 1 forbids adding one. |
| `scripts/reconcile-schema-after-pgschema.sql` | Idempotent convergence, plus a live assertion, for anything `pgschema` does not preserve: seed rows, some storage parameters, partition attachment, and the shapes listed in AGENTS.md *Common Gotchas* #7. |
| `crates/buzz-push-gateway/migrations/`, `crates/buzz-push-gateway/schema/`, **and** the relay copies | The six `push_gateway_*` tables have two homes. The gateway applies its own migration history to its own database, through a pre-install/pre-upgrade Helm Job ([push-gateway-deployment.md](push-gateway-deployment.md)). `crates/buzz-push-gateway/schema/tables/public/` holds the gateway's declarative end state, one table per file; its parity test fails when it drifts from the gateway migrations. The relay schema also defines them: `migrations/` (`0015`, `0043`, `0045`, `0060`), `schema/tables/public/push_gateway_*.sql`, and `schema/seeds/push_gateway_*.sql`. Until the duplication is removed, a gateway schema change goes in both, as relay `0060` mirrors gateway `0006`. Every rule here applies to both. The target is for the gateway to own its tables alone, in its own migrations and declarative schema; do not add new gateway tables to the relay schema. |

A fresh desired-state database and a migrated database MUST converge on the
same live catalog. The desired-state layout rule of `just migration-lint`
(crate `crates/buzz-migration-lint`) checks file structure only, in `schema/`
and in `crates/buzz-push-gateway/schema/`. Parity tests cover selected
surfaces, and the full drift gate does not exist yet. For tables and indexes
you touch, add or extend a parity assertion that compares the live catalog from
both bootstrap paths, following
`admin_schema_parity_between_desired_state_and_migrations`, which stays the
live-catalog backstop. A string match against `schema.sql` does not count.

The migration lint (`just migration-lint`) also applies these rules to the
relay's migration history. Every table not registered in
`_operator_global_tables` has `community_id NOT NULL`. On those tables, every
primary key, unique constraint and unique index leads with `community_id`; the
`delivery_log` partitioned primary key is the one exception. `channels.community_id`
is never changed after insert. The lint reads only the migrations. Registering
an operator-global table in the other two places in the provenance-only
checklist under Rule 1 is a review step, not a lint check.

### 5. Every schema change is backward compatible with the running app

Buzz supports two ways of applying migrations, and every change MUST be safe
under both:

- **Auto-migration.** The relay binary defaults `BUZZ_AUTO_MIGRATE` to off,
  but the Helm chart defaults `migrate.autoMigrate` to `true`. With it on, the
  first new pod migrates at boot while old pods are still serving.
- **Out of band.** An operator applies the migrations while the current relay
  keeps serving traffic, then deploys the new relay. Block's hosted
  deployment works this way at scale, with `migrate.autoMigrate=false`.

Either way, for a period the **old relay runs against the new schema**. If the
new relay is rolled back, the old relay runs against the new schema again.
Every migration MUST be safe for the currently deployed release to read and
write against.

The relay has no general schema-version compatibility check. It verifies only
specific catalog surfaces, such as the deletion serving fence, so the ordering
below is the main protection. When
`BUZZ_AUTO_MIGRATE` is on, an older binary refuses a database that has
migrations it does not know (sqlx `VersionMissing`), so `helm rollback` with
auto-migration on fails at startup, and so does any old pod that restarts
mid-rollout after a new pod has migrated. A rollback therefore depends on the
older binary not running the migrator. Making rollback work under
auto-migration is part of supporting both modes.

One feature therefore usually ships as several PRs, each deployed before the
next starts:

1. **Expand (schema).** Add only things the old relay ignores: nullable columns,
   columns with a constant default, new tables, new indexes. Add nothing the old
   relay could violate.
2. **Deploy (code).** Ship the relay that writes the new shape on every write
   path and reads both old and new rows correctly.
3. **Backfill (data).** After the new code is fully rolled out and old writers
   are drained, repair historical rows with a backfill (Rule 3). Readers stay
   correct for both repaired and unrepaired rows throughout.
4. **Contract (schema, then code).** After the backfill completes and
   validates, add the constraints you wanted from the start: `NOT NULL`,
   `CHECK`, `UNIQUE`. When nothing deployed still reads them, drop the old
   columns, indexes, triggers, or functions. Each tightening is its own
   migration, applied after the release that stops depending on the old shape.

Skip a step only when it has nothing to do. For example, a new table with no
historical data needs no backfill.

**Under auto-migration the steps can collapse.** The migrator applies every
pending migration at one boot, before the new code serves and before any
backfill or repair script runs. An operator who upgrades across several
releases therefore applies expand and contract together. How auto-migration
should order such an upgrade is unresolved. Until it is, a contract depends on
one or both of these, and each is handled differently:

- **Data (a backfill or repair has run).** The contract migration MUST fail
  closed when it has not. `VALIDATE CONSTRAINT` and `SET NOT NULL` already
  fail on unrepaired rows. A contract that drops a column or table, or
  otherwise loses data, MUST first check that the backfill or repair has
  completed, and `RAISE` from a top-level `DO` block when unrepaired rows
  remain. The PR MUST add a Postgres-gated test that applies the expand and
  contract migrations in one run against unrepaired rows and asserts the
  migration errors without dropping data.
- **Writers (a release that changes how the app writes is fully deployed).**
  Dropping a trigger, function, or foreign key whose work moved into the app,
  and adding a constraint that old writers could violate, depend on a release,
  not on rows. No row check can prove it: the data may already be valid, or
  there may be nothing to backfill, while old writers still serve.
  Auto-migration does not protect this case.

For either kind, the release notes MUST name the release to stop at (the one
that ships the writer) and any repair to run there, before upgrading past the
contract release. A failed data check stops the relay from starting. That is
an outage, not data loss, but recovery is not clean: the expand migrations
before the contract have already committed, so an old pod that restarts hits
`VersionMissing`.

#### What breaks the old relay

| Change | Why it breaks | Safe form |
|---|---|---|
| Add a `NOT NULL` column without a default | Old `INSERT`s omit it and fail | Add it nullable, deploy writers, backfill, then add the constraint (see below) |
| Rename a column or table | Old queries reference the old name | Add the new name, dual-write, backfill, move readers, then drop the old name |
| Change a column type | Old binds and decodes mismatch, and the change may rewrite the table | Add a new column and migrate through the expand/contract sequence |
| Add `CHECK`, `UNIQUE`, or a narrower index | Old writes violate it, or an old `ON CONFLICT` target no longer matches an index | Deploy writers that satisfy it, backfill, then add it. Add a `CHECK` as `NOT VALID`, then `VALIDATE CONSTRAINT` in a later step. Keep every index an old `ON CONFLICT` names until no deployed code uses it |
| Add an enum value that new code writes | Old code fails to decode the unknown variant | Deploy readers that accept the value, then deploy writers that produce it |
| Drop a column, table, index, trigger, function, or FK | Old code reads it or relies on its side effect | Contract step only, after the release that stops relying on it is fully deployed |
| Add a table with a `community_id` column | With a release that skips unlisted tables, nothing breaks: the old relay and deletion executor skip the table and do not delete its rows, so follow the rollout order above before any writer ships. An older release that checks the catalog exactly blocks every deletion request until it is upgraded | Add the table to `EXPECTED_SCOPED_TABLES` and `PURGE_SCOPED_TABLES` in the PR that adds the migration (CI fails otherwise). To keep a rollback target able to delete its rows, first ship a release that lists it in `PENDING_SCOPED_TABLES`. For a tenant-owned table, only after the desired-state change in Rule 1 |
| `SELECT *` or `RETURNING *` decoded by position | Column order differs between desired-state and migrated databases and changes when columns are added | Select named columns |

#### Adding `NOT NULL` to a populated table

`ALTER TABLE ... SET NOT NULL` scans the whole table under `ACCESS EXCLUSIVE`.
Instead, ship three migration files, each its own step. sqlx runs each file in
a transaction, which `SET LOCAL` needs; pasted into autocommit `psql`,
`SET LOCAL` only warns and has no effect.

```sql
-- contract migration A
SET LOCAL lock_timeout = '5s';
ALTER TABLE t ADD CONSTRAINT t_col_not_null CHECK (col IS NOT NULL) NOT VALID;

-- contract migration B (separate step; scans but does not block writes)
SET LOCAL lock_timeout = '5s';
ALTER TABLE t VALIDATE CONSTRAINT t_col_not_null;

-- contract migration C (PostgreSQL 12+ uses the validated CHECK and skips the scan)
SET LOCAL lock_timeout = '5s';
ALTER TABLE t ALTER COLUMN col SET NOT NULL;
ALTER TABLE t DROP CONSTRAINT t_col_not_null;
```

The desired-state file declares only the final `col ... NOT NULL`, and that
change lands in the same PR as migration C. Until then, the desired state keeps
the column nullable. Between A and C, migrated databases carry
`t_col_not_null` and fresh ones do not, so exclude that constraint from any
parity assertion on the table for that window.

#### Retiring a trigger, function, or foreign key

1. Ship application code that does the trigger's work, or the foreign key's
   check and cascade, while the database object is still in place. The two
   paths MUST be idempotent with each other, so the duplicate work is harmless.
2. After that release is fully deployed, drop the database object in a
   separate migration. Remove it from `schema/` in the same PR. The release
   notes name the step-1 release as a required stop (Rule 5).
3. Removing a guard requires a falsifiable test showing that the application
   path enforces what the guard enforced.

pgschema cannot drop a trigger or foreign key from a partitioned table: it
plans a drop for each partition's copy, which PostgreSQL refuses (`2BP01`) or
which the parent's drop already removed (`42704`). A deployment that applies
`schema/` with pgschema applies the dropping migration first, under that
migration's lock budgets, then runs pgschema. For the trigger drops see
[trigger-retirement-deployment.md](trigger-retirement-deployment.md); for the
foreign keys on `events` and, before `20261209173346` dropped it, `delivery_log`, apply
`0104`.

### 6. Bound every lock and statement

- Every migration MUST start with `SET LOCAL lock_timeout` (enforced by
  `just migration-lint` after `0066`, and after `0006` for push gateway), and
  SHOULD
  set `SET LOCAL statement_timeout` when a statement can scan. A migration that
  cannot get its lock fails and is retried. It MUST NOT queue behind
  traffic on a hot table.
- With `BUZZ_AUTO_MIGRATE` on, migrations are the whole upgrade procedure, so
  every migration MUST apply its own change on a database that holds data. A
  migration MUST NOT refuse to run because a table has rows: every
  auto-migrating relay with data would crash-loop on that version until
  someone intervened by hand.
- In `migrations/`, a new index on an existing table is built by the
  migration itself. Skip `CREATE INDEX` when `to_regclass` finds the index,
  otherwise build it inline under the migration's lock and statement budgets,
  then verify its definition and flags, as `0049` does. A deployment too
  large for those budgets runs with auto-migration off and applies migrations
  out of band; only such a deployment prebuilds the exact index with
  `CREATE INDEX CONCURRENTLY` (procedure in
  [thread-window-deployment.md](thread-window-deployment.md)) before applying
  the migration, which then verifies it. Frozen migrations `0076`, `0078` and
  `0081` predate this rule; the startup runner builds their indexes first
  (`INLINE_INDEX_BUILDS` in `crates/buzz-db/src/runtime/migration.rs`). A
  source test rejects any other migration that raises `'prebuild …'`; it
  matches that wording only, so review must catch other refusals.
  Partitioned parents need per-partition concurrent builds attached to an
  `ON ONLY` parent index.
- The declarative schema source declares indexes with plain `CREATE INDEX`.
  The tool that applies it out of band decides how to build them online, so
  `schema/` files MUST NOT add `CONCURRENTLY`. The desired-state layout rule of
  `just migration-lint` rejects it.
- A change MUST NOT rewrite or fully scan a large table under a
  write-blocking lock. That includes column type changes, volatile defaults,
  `SET NOT NULL` without a validated check, and changes to the generated
  `events.search_tsv` column. Use the expand/contract forms above.
- Write changes that out-of-band apply can make online: `CREATE TABLE`,
  `CREATE INDEX`, and bounded `ALTER TABLE` on tables below a size ceiling,
  with short lock and statement budgets. Do not rely on a multi-statement
  change applying atomically. A change outside that envelope needs a
  separately reviewed operational procedure, and the PR MUST say so.

### 7. Old and new relays coexist during rollout

Rolling deploys run two relay versions against one database. Durable records
written by the new release, such as backfill rows, outbox items, and new enum
values, MUST be handled safely by the old one. This means ignoring them,
leaving them for the new release, or failing closed. The old release MUST NOT
misinterpret them.

### 8. Every tenant statement filters on `community_id`

A statement that reads or writes a tenant table (the deletion catalog lists
them) MUST filter on `community_id`. `just scope-lint-check` checks every
statement in `crates/buzz-db` and runs in CI. See
[crates/buzz-scope-lint](../crates/buzz-scope-lint/src/lib.rs) for the rules.

The lint fails closed: it passes a statement only when it can prove the
filter. A store call whose first statement is `scope.fleet_key()?;` takes
`Scope::Fleet` and may work across communities. Any other
statement the lint cannot pass needs a comment with a reason:

- `// scope-lint: fleet: <reason>` for cross-community work in a function that
  takes no `Scope`, such as a background sweep.
- `// scope-lint: manual: <reason>` for SQL built at run time, text the lint
  cannot parse, or a filter it cannot prove, after checking by hand that it
  filters on `community_id`. Inside a function body or above a function, a
  `manual` comment covers only SQL the lint cannot check, and only the first
  dynamic site after it, so a checkable statement or a second builder added
  later is still checked. Call `sqlx` query functions by their full path
  (`sqlx::query`); the lint fails a `use` that imports one. The
  text a `sqlx` call sends is SQL as a whole when it resolves to static text (a
  literal, an `include_str!` file, a `concat!` of literals, a const, or a `let`
  of one); any other argument is a dynamic site.

### 9. Membership reads name their roles

A `writer` member may post in a channel but not read it, and its row is an
active `channel_members` row like any other. So a statement that reads active
membership (`removed_at IS NULL`) MUST also compare `role` in the same
subquery or `UNION` arm, for example `role <> 'writer'` for read access;
`role` in a SELECT list does not count. A statement that means every member,
writers included (rosters, removals, write authority, DMs, which refuse
writers), carries `// scope-lint: roster: <reason>` instead. The same
`just scope-lint-check` checks this for static SQL; check dynamic SQL by hand
under its `manual` comment.

## Review checklist

A PR that touches the schema or a schema-dependent query states in its
description:

- [ ] Which phase this is (expand, deploy, backfill, or contract), and which
      PRs or releases come before and after it.
- [ ] That no trigger, function, procedure, rule, or foreign key is added.
- [ ] That no migration mutates existing rows, and the backfill ID (or,
      until the framework ships, the `scripts/maintenance/` script and how it
      takes the community deletion lock) for any repair.
- [ ] For a contract migration, how it fails closed when its backfill has not
      run, and which writer release the release notes name as a required stop.
- [ ] That every location in Rule 4 is updated, with a catalog-level parity
      test for each changed table and index.
- [ ] That the currently deployed relay works against the new schema, and how
      that was checked.
- [ ] Lock and statement timeouts, how each new index is built inline, and
      any prebuild step for deployments that apply migrations out of band.

## Related documents

- [ARCHITECTURE.md](../ARCHITECTURE.md): *Supported Writer Contract* and the
  `buzz-db` crate.
- [data-backfills.md](data-backfills.md): the backfill specification.
- [multi-tenant-conformance.md](multi-tenant-conformance.md): tenant-scoping
  obligations.
- [thread-window-deployment.md](thread-window-deployment.md): the brownfield
  concurrent-index procedure.
- [crates/buzz-db/TESTING.md](../crates/buzz-db/TESTING.md): desired-state
  and migration-mode tests.
- `schema/schema.sql` header: the desired-state layout.

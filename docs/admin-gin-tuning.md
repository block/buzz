# Tune GIN storage parameters online

`buzz-admin tune-gin-index` inspects, tunes, or resets `gin_pending_list_limit`
and `fastupdate` on physical leaf indexes of a partitioned (or standalone) GIN
index. PostgreSQL rejects `ALTER INDEX <parent> SET (...)` on partitioned
indexes (`relkind = 'I'`), so this command expands the root index recursively
via `pg_inherits` and operates on one leaf index (`relkind = 'i'`) per bounded
transaction.

Use the writer `DATABASE_URL` with the index owner's PostgreSQL credentials (or
equivalent privileges), as with other writer admin commands. This command does
not need a relay connection or Redis. It is deployment-wide physical index
maintenance; it neither changes event rows nor changes membership or visibility.

## Command options

```bash
buzz-admin tune-gin-index --dry-run
buzz-admin tune-gin-index --pending-list-limit-kb 512 --apply
buzz-admin tune-gin-index --partition events_p2026_12 --pending-list-limit-kb 512 --apply
buzz-admin tune-gin-index --reset --apply
```

- `--index` defaults to `idx_events_tags_gin` (unqualified, resolved in the
  connection's current schema).
- `--partition` targets one leaf table name or leaf index name. Unknown names,
  leaves outside the current schema, and invalid/unready/dead indexes fail
  preflight before any leaf is altered.
- `--pending-list-limit-kb` accepts `64..=65536` KiB (recommended starting point:
  `512` or `256`).
- `--fastupdate` accepts `true` or `false`.
- `--reset` resets both `fastupdate` and `gin_pending_list_limit` back to
  PostgreSQL defaults (mutually exclusive with `--pending-list-limit-kb` and
  `--fastupdate`).
- `--dry-run` is the default unless `--apply` is passed. It inspects current
  `reloptions` and reports rollover warnings for the requested change without
  mutating any index.
- `--no-clean-pending-lists` skips `gin_clean_pending_list` after each leaf. By
  default, cleanup runs in a separate bounded transaction after `ALTER INDEX`
  commits so relcache invalidations broadcast first and cleanup failures never
  roll back committed storage parameters.
- `--lock-timeout-ms` bounds each `ALTER INDEX` lock wait (`10..=30000`,
  default `250`).
- `--lock-retries` bounds retries after PostgreSQL lock timeout `55P03`
  (`0..=20`, default `3`).
- `--lock-retry-backoff-ms` sets the base backoff in milliseconds for bounded
  exponential jittered retries (`1..=5000`, default `100`).
- `--statement-timeout-secs` bounds each statement transaction (`1..=600`,
  default `60`).

## Locking, retries, and failure behavior

- **Per-leaf `AccessExclusiveLock`:** `ALTER INDEX ... SET (...)` and
  `ALTER INDEX ... RESET (...)` acquire `AccessExclusiveLock` on that leaf index
  for the duration of the short metadata transaction. Keep `--lock-timeout-ms`
  subsecond (default `250` ms) so a queued `ALTER INDEX` aborts quickly instead
  of stalling concurrent reads behind its lock wait.
- **No-op skip and cleanup retry:** If a leaf already has the requested
  `reloptions` (or has no tunable `reloptions` on `--reset`), `ALTER INDEX` is
  skipped completely (`alter_skipped: true`, `alter_attempts: 0`), avoiding
  `AccessExclusiveLock`. Pending-list cleanup still runs unless
  `--no-clean-pending-lists` is set, so re-running the same command safely
  retries a failed cleanup without re-acquiring `AccessExclusiveLock`.
- **Bounded jittered retry:** Only PostgreSQL `55P03` (`lock_not_available`)
  triggers a retry, sleeping in `[cap/2, cap]` where
  `cap = min(backoff_ms * 2^retry, 5000)` ms.
- **Stop on first `ALTER INDEX` failure:** If a leaf's `ALTER INDEX` fails after
  exhausting retries (or fails with a non-lock error), the run stops immediately
  without attempting remaining leaves (`stopped_on_error: true`) and exits
  nonzero. Earlier completed leaves remain recorded in the JSON report.

Output is pretty-printed JSON with `schema_version: 1` and a `report` containing
`dry_run`, `index`, `indexes_matched`, `indexes_updated`, `indexes_skipped`,
`stopped_on_error`, `total_pages_cleaned`, `warnings`, and per-leaf entries
(`schema_name`, `index_name`, `table_name`, `reloptions_before`,
`reloptions_after`, `alter_skipped`, `alter_attempts`, `pages_cleaned`,
`duration_ms`, `error`).

## Partition rollover inheritance

During partition maintenance (`maintain_partitions`), newly created monthly
partitions and replacement catch-alls inherit GIN storage parameters according to
two rules:

1. **Uniform non-default settings:** When every existing leaf of the partitioned
   GIN index shares the same non-default tuning, newly created partitions inherit
   that tuning automatically.
2. **Mixed settings:** When leaves disagree (for example after a single-leaf
   canary run or a run that stopped early), partition maintenance only inherits
   tuning when it replaces a catch-all partition (such as `events_p_future`)
   that itself has tuning to copy. If the replaced catch-all uses PostgreSQL
   defaults, or no catch-all is replaced, newly created partitions use
   PostgreSQL defaults and partition maintenance logs a warning.

A single-leaf run (`--partition <leaf>`) never modifies already-created sibling
or future monthly partitions; those partitions remain at PostgreSQL defaults
until tuned. Both `--dry-run` and `--apply` populate `report.warnings` whenever
already-created or newly created future partitions would use defaults.

## Staging-first operator rollout

Validate the full sequence in a staging deployment before touching production.

### 1. Dry run in staging

Inspect current leaf `reloptions` and confirm there are no unexpected warnings:

```bash
buzz-admin tune-gin-index --dry-run
```

Preview a single-leaf canary first (replace `events_p2026_12` with the current
active monthly partition from the dry-run output):

```bash
buzz-admin tune-gin-index \
  --dry-run \
  --partition events_p2026_12 \
  --pending-list-limit-kb 512
```

Expect `warnings` to note that sibling and future partitions (including
`events_p_future`) will remain at PostgreSQL defaults during the single-leaf
canary.

### 2. Choose the lock budget

Start with the default subsecond lock budget and bounded retries:

- `--lock-timeout-ms 250`
- `--lock-retries 3`
- `--lock-retry-backoff-ms 100`
- `--statement-timeout-secs 60`

On a busy writer where cross-partition reads must not queue even briefly, lower
`--lock-timeout-ms` (for example `100`–`150`) and increase `--lock-retries` (for
example `5`–`8`) rather than raising `--lock-timeout-ms` into multi-second
territory.

### 3. Apply in staging (canary leaf, then all leaves)

Apply to one leaf first and verify it commits cleanly without lock errors:

```bash
buzz-admin tune-gin-index \
  --apply \
  --partition events_p2026_12 \
  --pending-list-limit-kb 512 \
  --lock-timeout-ms 250 \
  --lock-retries 3 \
  --lock-retry-backoff-ms 100 \
  --statement-timeout-secs 60
```

Once the canary leaf succeeds and read/write latency looks healthy, apply across
all leaves so every existing monthly partition and `events_p_future` share the
same tuning for rollover inheritance. The already-tuned canary leaf will skip
`ALTER INDEX` (`alter_skipped: true`):

```bash
buzz-admin tune-gin-index \
  --apply \
  --pending-list-limit-kb 512 \
  --lock-timeout-ms 250 \
  --lock-retries 3 \
  --lock-retry-backoff-ms 100 \
  --statement-timeout-secs 60
```

If any leaf fails only during `gin_clean_pending_list` (exit status `1`),
re-run the exact same command (or target `--partition <leaf>`): already-tuned
leaves skip `ALTER INDEX` and retry cleanup without requesting
`AccessExclusiveLock`.

### 4. Verify in staging

Confirm every leaf reports the expected `reloptions_before` and `warnings` is
empty:

```bash
buzz-admin tune-gin-index --dry-run
```

Optionally verify directly in PostgreSQL:

```sql
SELECT t.relname AS table_name, c.relname AS index_name, c.reloptions
FROM pg_catalog.pg_inherits h
JOIN pg_catalog.pg_class parent ON parent.oid = h.inhparent
JOIN pg_catalog.pg_class c ON c.oid = h.inhrelid
JOIN pg_catalog.pg_index i ON i.indexrelid = c.oid
JOIN pg_catalog.pg_class t ON t.oid = i.indrelid
WHERE parent.relname = 'idx_events_tags_gin'
ORDER BY t.relname;
```

Run `buzz-admin partition-audit` and, after the next partition creation or
rollover, re-run `buzz-admin tune-gin-index --dry-run` to confirm newly created
partitions inherited `gin_pending_list_limit=512`. Monitor tag-containment read
latency and event insert latency in staging before proceeding.

### 5. Roll out to production

Repeat steps 1–4 in production during a low-traffic window using the verified
lock budget. If `stopped_on_error: true` occurs under peak traffic, inspect the
JSON output to see which leaves completed, wait for contention to subside (or
tighten `--lock-timeout-ms` with more retries), and re-run the same command;
already-updated leaves will be skipped automatically.

### 6. Reset / rollback steps

Preview a full reset back to PostgreSQL defaults:

```bash
buzz-admin tune-gin-index --dry-run --reset
```

Apply the reset with the same subsecond lock budget (add
`--no-clean-pending-lists` if you only want to revert storage parameters without
flushing pending lists):

```bash
buzz-admin tune-gin-index \
  --apply \
  --reset \
  --lock-timeout-ms 250 \
  --lock-retries 3 \
  --lock-retry-backoff-ms 100 \
  --statement-timeout-secs 60
```

Verify every leaf returned to defaults (`reloptions_before: []`, `warnings: []`):

```bash
buzz-admin tune-gin-index --dry-run
```

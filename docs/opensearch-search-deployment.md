# OpenSearch message index deployment

With `BUZZ_OPENSEARCH_URL` set, the relay keeps an OpenSearch index of
messages up to date through the `search_outbox` table, and backfills the
messages stored before it was set. Searches run on Postgres unless the
`buzz.relay.search.backend` flag says otherwise.

| Variable | Meaning |
| --- | --- |
| `BUZZ_OPENSEARCH_URL` | HTTP(S) cluster URL without credentials, query or fragment. Unset turns indexing off. |
| `BUZZ_OPENSEARCH_USERNAME`, `BUZZ_OPENSEARCH_PASSWORD` | Optional basic auth. Set both or neither. |
| `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE` | Optional AWS SigV4 request signing, for Amazon OpenSearch Service: `es` for a managed domain, `aoss` for a Serverless collection. Unset turns signing off. Not combined with basic auth. |
| `BUZZ_OPENSEARCH_AWS_REGION` | Region to sign for. Defaults to `AWS_REGION`, then `AWS_DEFAULT_REGION`. Signing needs one of them. |
| `BUZZ_SEARCH_INDEXER_WORKERS` | Indexer workers on the relay that holds the lease: 1 to 32, default 1. Each holds one connection, in an open transaction, for the length of a bulk request. The connections come from the indexer's own writer pool, not `BUZZ_DB_POOL_SIZE`, so a slow cluster never takes connections from serving writes. That pool allows the workers plus two (the lease holder's other queries and the outbox depth sampler) and opens connections only on the relay that holds the lease. A relay that loses the lease keeps its idle ones until the pool's reaper finds them older than `BUZZ_DB_MAX_LIFETIME_SECS` or idle for 10 minutes; the reaper runs every `BUZZ_DB_MAX_LIFETIME_SECS` or every 10 minutes, whichever is shorter, so with the default 300-second lifetime they close within about 10 minutes. Budget Postgres `max_connections` for up to that many writer connections beyond `BUZZ_DB_POOL_SIZE` on the lease holder, and on the previous one until its connections close. The `buzz.relay.search.indexer-workers` flag can lower the count while the relay runs, never raise it ([Controlling the indexer at runtime](#controlling-the-indexer-at-runtime)). |

## AWS request signing

With signing on, the relay takes credentials from the standard AWS chain:
environment variables, the shared profile, a web identity token, then the
container or instance role. It reloads them before they expire, and static
keys every 15 minutes, so role credentials and a key changed in the shared
profile are picked up without a restart. The identity needs HTTP access to
the domain or, for Serverless, a data access policy on the collection and its
`buzz-*` indexes plus `aoss:APIAccessAll`.

When a load fails, the relay logs only the kind of error. For the cause, add
`aws_config=warn` to `RUST_LOG`. That output can include what a
`credential_process` helper printed, so make sure the helper prints no
secrets. A helper should also bound its own run time: the relay gives up on a
load that takes too long but does not stop a helper that hangs.

## Rollout order

1. Deploy a release that lists `search_outbox` and `search_backfill` as
   pending deletion-scoped tables
   ([block/buzz#9871](https://github.com/block/buzz/pull/9871)). Deletion
   code that predates it rejects the catalog once migration `0106` runs,
   which stops community deletion.
2. Deploy the release with migrations `0106` to `0110`. Nothing is queued
   until the setting is on.
3. Set `BUZZ_OPENSEARCH_URL` on every relay in one deploy. A relay queues
   only its own writes, so one without the setting leaves the index without
   the messages it stores and with the ones it deletes. A relay with it
   refuses to start before the migrations have run. The backfill starts with
   the first relay to hold the lease. To queue writes before anything is
   indexed, set `buzz.relay.search.indexer-enabled` to `false` before this
   deploy and back to `true` when indexing should start
   ([Controlling the indexer at runtime](#controlling-the-indexer-at-runtime)).

If a relay without the setting ran after the backfill started, wait until
every relay has it, then replace the index while searches run on
Postgres ([Replacing the index](#replacing-the-index)). The relay creates the
new generation, waits 30 seconds before its first write, and backfills every
community into it. Running `DELETE FROM search_backfill` without replacing
the index is not enough: the backfill reads only live messages, so it would leave the
documents of messages deleted in the meantime. Deleting one community's row
backfills that community again.

### Index generations

Each index the relay creates is a numbered generation, recorded in the
deployment-wide `search_index_generations` table: generation `N` is an
index `buzz-messages-v4-gN-<suffix>`, written only through its own alias
`buzz-messages-v4-gN-<suffix>-write`. The suffix is random, so neither name
is ever reused, not even when a Postgres restore hands out a generation
number again while the cluster kept that generation's index. A cluster that
still resolves a deleted index's name for a while (as OpenSearch Serverless
can) never sends a write meant for the new index to the old one. The indexer
clears a queued row only when the cluster answers that the document landed
in the active generation's index; any other answer keeps the row queued and
counts `buzz_search_index_misrouted_total`. Searches read the active
generation's index by name, checking the table at most every 5 seconds.
Backfill progress records the generation it was made for, so a new
generation backfills every community without clearing the old progress.

The first relay with migration `0113` to hold the indexer lease records the
index the alias `buzz-messages` points at (such as `buzz-messages-v3`, from
before generations) as generation 1 and keeps its backfill progress. An
adopted index of a mapping version the relay does not support is never
written: indexing stops until an operator
[replaces it](#replacing-the-index). With no such index it records
and creates `buzz-messages-v4-g1-<suffix>`. It also creates a
generation an operator recorded with `buzz-admin search-index replace`.
Nothing else changes generations: when the active generation's index is
missing, or present without its write alias (created again under its old
name by something else), the lease holder never recreates or replaces it. Each
pass logs an error, sets `buzz_search_index_unavailable` to `1`, and leaves
the rows queued until an operator replaces the index.

The recorded index names carry the index prefix. A relay whose configured
prefix differs from the recorded generation's refuses to index or search
through OpenSearch and logs why: restore the prefix, or delete that index
and its `search_index_generations` rows to start over under the new one.

Every index also carries the alias `buzz-messages`. A relay or
`buzz-admin deletions` from before generations starts each indexing pass and
each search purge by checking that this alias points only at its own
index, such as `buzz-messages-v3`. So it keeps working while generation 1 is that index,
and once a later generation exists its passes and purges fail with "alias
points at ..." instead of writing. One case it does not cover: if the index
is lost while such a relay holds the indexer lease, that relay creates
its index again under the reused name and indexes into it. A
relay with generations never takes that index back: when it next holds the
lease it reports the index unavailable. Upgrade every relay, then replace
the index; the old relay's check fails once the new generation exists, and
retiring generation 1 deletes the recreated index.

#### Upgrade order

1. Deploy the release with migration `0113` to every relay and to
   `buzz-admin deletions`. Mixed old and new relays are safe while generation
   1 is active.
2. Deploy the release with migration `0125` (adds nullable
   `search_outbox.generation` for per-generation targeting and indexer
   fan-out) and migration `0126` (adds nullable
   `search_index_generations.promoted_at` for the post-promote drain window).
   Both are expand-only migrations: older relays ignore the new columns safely
   during rollout, and every relay must run this release before an operator
   runs `buzz-admin search-index start`.
3. Before an index is replaced or rebuilt, make sure no relay or deletion
   executor from before generations still runs: one that holds the indexer
   lease cannot index into a later generation, and one running a community
   deletion would retry until it is upgraded.

### Blue/green rebuild (zero-downtime)

Use the blue/green flow (`start` → `promote` → `retire`, or `abort` to cancel)
to rebuild the message index from Postgres without dropping
`buzz.relay.search.backend` to `0` or interrupting live searches. The new
generation is always built at the newest mapping version of the release
running `start`, so the same flow also
[changes the mapping](#changing-the-mapping).

**Prerequisite:** every running relay must be on the release that supports
blue/green fan-out and backfill fencing (migrations `0125` and `0126`) before
running `start`. An older relay taking the indexer lease mid-build would drain
tagged rows into `active` instead of `building`. When the rebuild changes the
mapping, every relay must also support both the active generation's version
and the new one, from before `start` until after `promote`: see
[Changing the mapping](#changing-the-mapping).

1. Confirm the active generation's backfill is complete:
   `buzz-admin search-index list` shows `"state": "active"` and
   `"backfill_remaining": 0`.
2. Start the build: `buzz-admin search-index start`. This records
   `max(generation) + 1` as `building` while `active` keeps serving every
   search. The command refuses if `active`'s backfill is incomplete, its
   mapping version is not one the release supports, or a `building`
   generation already exists.
   The indexer lease holder creates the `building` index, waits the 30-second
   settle time (without pausing live writes to `active`), backfills every
   community into `building` with generation-tagged outbox rows, and dual-writes
   all live inserts, edits and deletes to both `active` and `building`.
3. Monitor progress with `buzz-admin search-index list` and
   `buzz_search_backfill_remaining_communities` (both report the `building`
   generation's backfill while one exists) until `"created": true` and
   `"backfill_remaining": 0`.
4. **To cancel instead of promoting**, run
   `buzz-admin search-index abort --generation <B>`. In one serialized
   transaction it fences `<B>` (`building` → `retiring`, preventing a concurrent
   `promote`) and restores `search_backfill` rows to the `active` generation as
   complete so `active` is not re-backfilled; then it deletes the `<B>` index,
   verifies it is gone, and marks `<B>` `retired`. Leftover rows tagged for
   `<B>` are dropped at claim time. (If the OpenSearch delete fails, `<B>` stays
   `retiring` and can be cleaned up with
   `buzz-admin search-index retire --generation <B>`.)
5. **To cut over**, run `buzz-admin search-index promote --generation <B>`.
   Before switching, `promote` checks four guards (each with an explicit CLI
   override):
   - The `building` index is created and `backfill_remaining == 0`
     (`--skip-backfill-check`).
   - No unparked outbox rows remain tagged for `<B>`, and the oldest unparked
     `NULL`-generation row is within `--max-lag-secs` (default 60s)
     (`--skip-outbox-check`).
   - No parked outbox rows are tagged for `<B>` (`--skip-parked-check`). Parked
     `NULL` rows from before `start` do not block promotion.
   - One-sided document-count parity (`--skip-parity-check`): after refreshing
     both indexes where supported, `building` must not hold fewer documents
     than `active` by more than `max(1% of active, 10)` (and must not be empty
     when `active` has documents). `building` holding more than `active` never
     blocks.

   When every guard passes, `promote` atomically marks `active → retiring` and
   `building → active` with `promoted_at = now()` in one Postgres transaction.
   Relays switch reads within `CACHE_AGE` (5s) with no failed searches.
6. **Retire the old generation** after the drain window: wait at least 65
   seconds (`CACHE_AGE` 5s + `REQUEST_TIMEOUT` 30s + 30s buffer) so every
   in-flight search against the old index finishes, then run
   `buzz-admin search-index retire --generation <old>`. By default `retire`
   refuses until 65 seconds have elapsed since `promoted_at` on the Postgres
   clock (pass `--skip-drain-window` only if searches are no longer reading
   OpenSearch). Once the cluster confirms the index is gone, `<old>` is marked
   `retired` and community deletion stops purging it.

While a build is running, a missing or broken `building` index does not set
`buzz_search_index_unavailable` or block `active` indexing — the indexer logs
a warning and skips `building` on that pass, so watch relay logs (or `list`
stalling on `created: false` / `backfill_remaining`) to spot a broken build.
If the `active` index itself is lost mid-build, run
`buzz-admin search-index abort --generation <B>` first: `replace` refuses
while a `building` generation exists.

### Replacing the index

Use `replace` (instead of `start` / `promote`) to recover an `active` index
that is gone, was created again without its write alias, or has a mapping
version the running release does not support (`buzz_search_index_unavailable`
is `1`). To change the mapping, use
[Changing the mapping](#changing-the-mapping) instead: it keeps searches on
OpenSearch throughout.
It takes two `buzz-admin` commands run by hand, with the deployment's
`DATABASE_URL` and OpenSearch settings. Use the `buzz-admin` of the relay
release that should write the new index: it names the new index with its own
mapping version, and a relay of another version refuses to write it.

1. Set `buzz.relay.search.backend` to `0` (or `1`). Searches read the new index as soon
   as it is recorded, and it is empty until its backfill completes.
2. Find the active generation: `buzz-admin search-index list`.
3. Record its replacement: `buzz-admin search-index replace --active <N>`.
   The old generation becomes `retiring`. The command refuses, changing
   nothing, if `<N>` is no longer active, so running it twice replaces once.
   The indexer lease holder creates the new index, waits 30 seconds, and
   backfills every community into it.
4. Run `buzz-admin search-index list` until the new generation shows
   `"created": true` and `"backfill_remaining": 0`. Read it there, not from
   `buzz_search_backfill_remaining_communities`: until the indexer's next
   pass, that gauge and an empty outbox still describe the old generation.
   Then wait until active `search_outbox` rows have emptied and
   `buzz_search_outbox_parked` is `0`, or any parked rows are understood:
   a parked row's message is missing from the new index (see
   [What to watch](#what-to-watch)). Then set `buzz.relay.search.backend` back.
5. Retire the old generation: `buzz-admin search-index retire --generation
   <N>`. It deletes that index and marks the generation `retired` only once
   the cluster answers that the index is gone; if it still answers, run the
   command again. It refuses the active generation. Until a generation is
   retired, community deletion keeps purging its index.

To pause indexing without a restart, set `buzz.relay.search.indexer-enabled`
to `false` ([Controlling the indexer at runtime](#controlling-the-indexer-at-runtime)).
To turn it off for good, unset `BUZZ_OPENSEARCH_URL` and restart the relays. Queued
rows stay until it is back on. Keep `BUZZ_OPENSEARCH_URL` (and its auth or
SigV4 settings) configured on `buzz-admin deletions` while the index still
exists: once indexing has ever run, the database marks the index as maintained
and community deletion fails closed if `BUZZ_OPENSEARCH_URL` is unset.

To permanently decommission OpenSearch after stopping every indexing relay and
deleting the cluster or index, clear the queues and mark the version sequence
uncalled (preserving its high-water mark in case indexing is ever re-enabled):

```sh
psql -c "TRUNCATE search_outbox, search_backfill; SELECT setval('search_index_version', (SELECT last_value FROM search_index_version), false);"
```

## Operating

While OpenSearch is down the queue grows without bound. Check it with:

```sh
psql -c 'SELECT count(*) FILTER (WHERE parked_at IS NULL) AS queued, count(*) FILTER (WHERE parked_at IS NOT NULL) AS parked, min(created_at) FILTER (WHERE parked_at IS NULL) AS oldest_queued FROM search_outbox'
```

A batch's index write ends within 60 seconds, or within three quarters of
the database's `idle_in_transaction_session_timeout` (`BUZZ_DB_IDLE_TXN_TIMEOUT_MS`,
60 seconds by default) when that is shorter: 45 seconds by default. Postgres
ends a transaction that idles longer, which would lose the batch while its
request is still in flight. A lower timeout than a slow cluster needs for
one bulk request stops indexing; the queue keeps its rows.

The index holds the words of every indexed message, DMs included, so anyone
who can query the cluster can search them. Limit cluster access to the relays.

If you stream Postgres changes through logical replication, leave
`search_outbox` and `search_backfill` out of the publication. Their rows are
short-lived queue entries and progress markers.

After a point-in-time restore, or a cut-over to a cluster built by logical
replication (which copies no sequence values), the version sequence can be
far below the versions the index holds. The index then refuses changes to the
messages it holds: `buzz_search_index_version_conflicts_total` rises and their
rows stay in `search_outbox`. Rebuild the index (above), or move the sequence
past any version handed out before. The indexer takes far fewer than a
million values a second, so a value tied to the clock works after every
restore or cut-over:

```sh
psql -c "SELECT setval('search_index_version', GREATEST((SELECT last_value FROM search_index_version) + 1000000000000, 10000000000000000 + (EXTRACT(EPOCH FROM now())::bigint * 1000000)))"
```

## Controlling the indexer at runtime

Three flags, evaluated in the process (`relay`) context, steer the relay
that holds the indexer lease. It reads them at the start of every pass, so a
change usually applies within about 15 seconds (one pass of up to 10 seconds
plus the 5-second poll), plus the flag provider's own delay, with no restart.
It can take up to about 2 minutes while the indexer is backing off from
failures or throttling: a pass stops claiming batches after 10 seconds but
lets the bulk requests in flight finish (up to 60 seconds), and after a
failed or throttled pass the indexer waits up to 60 seconds before reading
the flags again. A pass already running finishes under the values it
started with; no claim in flight is cancelled. Unset, unreadable or deleted
flags, and a provider that is unavailable or panics, mean the defaults, so a
provider that panics resumes a paused indexer for each pass it panics on.
The `environment` provider is read only at startup.

| Flag | Default | Effect |
| --- | --- | --- |
| `buzz.relay.search.indexer-workers` | `0` | A positive value sets the drain workers, clamped to `BUZZ_SEARCH_INDEXER_WORKERS`. `0`, a negative value or no value means `BUZZ_SEARCH_INDEXER_WORKERS`. It also scales the backfill bound (two batches queued per worker) and each batch's share of a community's queue. |
| `buzz.relay.search.backfill-enabled` | `true` | `false` pauses backfill. |
| `buzz.relay.search.indexer-enabled` | `true` | `false` pauses all indexing. |

`BUZZ_SEARCH_INDEXER_WORKERS` stays the ceiling because the indexer's pool is
sized from it. To ramp throughput without restarts, deploy with a high
ceiling (up to 32, after budgeting the connections above) and
`buzz.relay.search.indexer-workers` at `1`, then raise the flag step by step
while you watch `buzz_search_indexed_documents_total`, the cluster's load and
throttling (`buzz_search_indexer_throttled_total`). Set it back to `0` to run
at the ceiling.

**Backfill paused.** No `search_backfill` step runs: neither into `active`
nor into a blue/green `building` generation, so the stored messages of a
community not yet backfilled are not queued. Everything else continues: rows
already queued (backfill rows included), live inserts, edits and deletes,
dual writes to a `building` generation, parked retries, and creating a
recorded generation's index. Nothing reports the backfill complete while it
is paused: `buzz_search_backfill_remaining_communities` and
`buzz-admin search-index list` keep the communities left, so
`search-index start` (which needs `active`'s backfill complete) and
`promote` (which needs `building`'s) refuse unless overridden.

**Indexing paused.** The lease holder sends nothing to OpenSearch: no index
check, adoption or creation (a deployment with no index yet gets none), no
backfill, drain or parked retry. It keeps the lease, so no other relay takes
over, and checks the lease and the flags every poll. Writes keep queueing in
`search_outbox`; nothing is lost, and the queue drains once the flag is back
on. Removing an individually deleted message, or an edited message's old text,
from the index waits too: a search can still match them, but every hit is
re-read from Postgres before it is returned, so neither is shown. `buzz_search_outbox_depth`, `buzz_search_index_lag_seconds`,
`buzz_search_outbox_parked`, `buzz_search_building_outbox_depth` and
`buzz_search_backfill_remaining_communities` keep reporting, so the queue's
growth stays visible. `buzz_search_index_unavailable` reads `0`, as on a relay
without the lease, because the index is not checked. Blue/green `promote`
refuses while rows tagged for the `building` generation, or live rows older
than its lag limit, wait in the queue. Community deletion does not depend on
the indexer: it purges and verifies the index itself, a paused indexer holds
no batch for its quiesce step to wait for, and the community's queued rows
are deleted with its other data.

Use it to turn on outbox writes before indexing starts, and to stop indexing
while OpenSearch is unhealthy. Alert on `buzz_search_indexer_enabled` being
`0` for longer than intended.

## Consistency check

The lag and queue metrics stay healthy when the index quietly differs from
Postgres: a document lost or brought back by one of the [known
gaps](#known-gaps) is simply never found, or found when it should not be. So
about once an hour (a random 45 to 75 minutes, the first one that long after
taking the lease) the relay holding the indexer lease checks a sample:

1. It picks up to 50 active communities in id order from a random id, DMs
   and private channels included.
2. In each, it takes up to 10 message events from a random point of the
   community and up to 10 from its deletions of the last 7 days, all stored
   (or deleted) more than 15 minutes ago. Events with a `search_outbox` row,
   queued or parked, are left out: their change is still on its way.
3. Whether the index should hold each one is the indexer's own read of the
   message: live and of a message kind. It looks them up by id in the active
   generation's index, one real-time `_mget` per community, so no refresh is
   needed. That real-time lookup has been exercised against self-hosted
   OpenSearch only.
4. It reads each disagreement again from Postgres and, if it still holds,
   counts it, logs it (`search index disagrees with Postgres`, with the event
   and community ids) and queues a `search_outbox` row for the active
   generation. The next drain writes or removes the document like any other
   change, so a repair needs no other step and a mismatch is counted once.

A run checks at most 1,000 documents, reads every table through an index
with a `LIMIT`, runs one query at a time on the indexer's pool, and stops
after 20 seconds. Drains wait while it runs.

It skips a community whose backfill of the active generation is not
complete, or with more than 2,000 queued rows, since its index is expected to
differ. It skips the whole run while `buzz.relay.search.indexer-enabled` is
off, after a pass that failed, and stops when the lease is lost or the active
generation changes (a promote or replace mid-run). While backfill is paused
it still checks the communities whose backfill is complete, and during a
blue/green build it checks `active` in the communities the build's backfill
has reached too (the build could only start once `active`'s backfill was
complete). A run counts mismatches and queues their repairs community by
community, so one that ends failed, timed out or skipped part-way (lease lost,
active generation changed) has already counted and queued those of the
communities it checked before.

It cannot see:

- **Stale text.** It checks only whether a document is there, not what it
  says, so a document holding a message's older text passes.
- **Hard-deleted events.** An event removed from `events` outright (account
  erasure, a purge, community deletion) leaves nothing to sample. Community
  deletion verifies its own purge.
- **Everything at once.** Each run samples; a rare mismatch is found over
  many runs, not in one. Recent deletions are sampled apart, since a deleted
  document left behind is the likeliest kind.

Alert on, for example:

- `increase(buzz_search_consistency_mismatches_total[6h]) > 0`: something
  drops or brings back documents. The repairs fix what was sampled, not the
  cause; find it from the logged events.
- `increase(buzz_search_consistency_runs_total{outcome="completed"}[3h]) == 0`
  while OpenSearch is in use: nothing is being checked, so a quiet mismatch
  counter means nothing.
- `increase(buzz_search_consistency_checked_documents_total[3h]) == 0` while
  OpenSearch is in use: runs complete but check no documents, for example
  because every sampled community is skipped as backfilling or busy.
- `increase(buzz_search_consistency_repair_failures_total[6h]) > 0`: repairs
  could not be queued, and their run counts as `failed`. Later runs sample
  other events, so the logged events can stay wrong until a run samples
  them again or the index is replaced.

## What to watch

| Metric | Act when |
| --- | --- |
| `buzz_search_index_lag_seconds` | It keeps growing: the indexer is failing or too slow. Measures active (`parked_at IS NULL`) rows only. After an outage it stays up for up to a minute. |
| `buzz_search_visibility_seconds` | Its p95 stays above 2 minutes: new messages take too long to show up in search. A sampled histogram of the time from when the relay began storing a message until a search returns it, refresh included ([below](#time-to-searchable)). It has no samples while the indexer is paused or stalled; watch `buzz_search_index_lag_seconds` then. |
| `buzz_search_visibility_probes_total` | `outcome="timed_out"` rises: a sampled message was not searchable 5 minutes after it was written. `outcome="visible"` counts the probes that succeeded. |
| `buzz_search_outbox_depth` | It keeps growing, as with the lag. Active (`parked_at IS NULL`) rows counted up to 100,000. |
| `buzz_search_building_outbox_depth` | It keeps growing while a blue/green build is not progressing: unparked `search_outbox` rows tagged for the `building` generation accumulate while `building` is skipped (not created, settling, backing off, or broken). A steady non-zero value up to the 2,000-row backfill bound is normal during an active backfill because backfill rows carry the same tag. If it keeps growing while the build stalls, fix the `building` index or run `buzz-admin search-index abort --generation <B>`, which retires the generation so claims drop its rows. `0` when no build exists; only the indexer lease holder sets it. |
| `buzz_search_outbox_parked` | Above `0` for a community: OpenSearch refused those documents for good and the indexer parked their outbox rows. |
| `buzz_search_index_rejected_total` | It rises steadily: the cluster refuses those documents for good (including rate-limited retries of parked rows). |
| `buzz_search_index_version_conflicts_total` | It is not zero: the version sequence handed out values again (below). |
| `buzz_search_index_unavailable` | It is `1` for more than a few minutes: the active generation's index is gone, was created again without its write alias, or has a mapping version this relay does not support, so nothing is indexed and `buzz_search_outbox_depth` grows. The relay's error log names the index. [Replace the index](#replacing-the-index). Only the indexer lease holder sets it, and a relay that loses the lease sets it to `0`. |
| `buzz_search_index_misrouted_total` | It is not zero: the cluster acknowledged writes in an index other than the active generation's. Their rows stay queued and are retried on every pass, so a steady rise stops indexing and grows `buzz_search_outbox_depth`. A short burst after an index is replaced is expected. If it keeps rising, check that the active generation's write alias points only at its index (`GET _alias/<index>-write`) and that the cluster's bulk responses name the physical index in `_index`. If they do not, set `buzz.relay.search.backend` to `0` and turn indexing off until that is fixed. |
| `buzz_search_backfill_remaining_communities` | It is the number of communities with stored messages not yet queued; `0` means every stored message is queued, not yet indexed. Move searches to OpenSearch once it is `0`, active `search_outbox` rows (`parked_at IS NULL`) have emptied, and `buzz_search_outbox_parked` is `0` (or any parked rows are understood). Right after a replacement it still describes the old generation, so check the new one with `buzz-admin search-index list` instead. Only the relay that holds the indexer lease sets it, once a pass; a relay that lost the lease stops reporting it after `BUZZ_USAGE_METRICS_IDLE_TIMEOUT_SECS`, so until then two relays may report it: read the largest (`max`). A missing series is not `0`. |
| `buzz_search_shadow_comparison_total` | In shadow mode: counts each comparison by `outcome` (`both_hits`, `both_empty`, `pg_only`, `os_only`, `pg_failed`, `os_failed`, `os_timeout`), `mode` (`fulltext`, `prefix`), and `sort` (`relevance`, `newest`). Watch `outcome="pg_only"` (Postgres found hits, OpenSearch returned none) and `os_failed` / `os_timeout`; triage anomalies via the `"search shadow comparison"` log line (`pg_only_ids` and `min_pg_only_age_secs`). |
| `buzz_search_shadow_overlap_ratio` | In shadow mode: the share of the top 10 hits both backends returned, labeled by `mode` and `sort`. `sort="newest"` should stay near `1.0` outside refresh lag and edited messages. |
| `buzz_search_requests_total{backend="opensearch", outcome="error"}` | It rises: at `2` each one is a failed search. `outcome="timeout"` counts the searches that ran out of time apart. |
| `buzz_search_opensearch_skipped_total` | Searches at `1` or `2` that ran on Postgres anyway, by `reason`. `unindexed_kinds` is a search naming a kind the index does not hold (people search) or no kinds, and `unsupported_syntax` a full-text search with a `"phrase"`, a `-word` exclusion or `or`, which the index does not parse yet. `shadow_busy` rising means shadows are being dropped because 32 are already in flight. `shadow_sampled_out` counts first-page shadow-eligible searches at `1` left unshadowed by `buzz.relay.search.shadow-sample-percent`; searches skipped as `unindexed_kinds` or `unsupported_syntax` keep those reasons. |
| `buzz_search_backend_flag_invalid_total` | It is not zero: `buzz.relay.search.backend` holds a value other than `0`, `1` or `2`, which means `0`. |
| `buzz_search_indexer_workers` | The drain workers in effect: `BUZZ_SEARCH_INDEXER_WORKERS`, lowered by `buzz.relay.search.indexer-workers`. Plot it beside `buzz_search_indexed_documents_total`. It reports the setting even while indexing is paused. |
| `buzz_search_indexer_enabled` | It is `0` for longer than intended: `buzz.relay.search.indexer-enabled` pauses all indexing, and the queue grows. |
| `buzz_search_backfill_enabled` | It is `0` for longer than intended: `buzz.relay.search.backfill-enabled` pauses backfill. |
| `buzz_search_consistency_runs_total` | No `outcome="completed"` run for a few hours while OpenSearch is in use. Counts each [consistency check](#consistency-check) by `outcome`: `completed`, `skipped` (indexing paused, the pass before it failed, the lease lost or the active generation changed) or `failed` (an error, the deadline, or a repair that could not be queued; the error is logged). |
| `buzz_search_consistency_checked_documents_total` | It stops rising: nothing is checked. |
| `buzz_search_consistency_mismatches_total` | It rises: the index lacked a message it should hold (`direction="missing"`) or held one it should not (`left_behind`). Each is logged with its event and community and queued for repair. |
| `buzz_search_consistency_repair_failures_total` | It is not zero: confirmed mismatches whose repair could not be queued. Each is logged with its event and community, and its run counts as `failed`. |

Only the indexer lease holder sets `buzz_search_indexer_workers`,
`buzz_search_indexer_enabled` and `buzz_search_backfill_enabled`, every pass
and every poll while paused; a relay that loses the lease sets them to `0`,
and other relays never set them. Read them with `max` across relays; with `max`,
`buzz_search_indexer_enabled` also reads `0` when no relay holds the lease.

None of these metrics has a community label except `buzz_search_outbox_parked`,
which has a series only for a community with parked rows (one whose rows
cleared reads `0` until the exporter drops it as idle): acting on a parked row
needs its community, and few communities have any. Logs name the community
of each rejection, version conflict, and completed backfill. The relay's
default log filter includes `buzz_search=info`; deployments that override
`RUST_LOG` (for example `error,buzz_relay=info`) must also include
`buzz_search=info` for indexer, backfill, and shadow comparison logs to be
emitted. To see which
communities are still backfilling and how far each has got:

```sh
psql -c "SELECT c.id, b.cursor_created_at, b.enqueued FROM communities c LEFT JOIN search_backfill b ON b.community_id = c.id WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL AND b.completed_at IS NULL"
```

A community with no `search_backfill` row has not started.

### Time to searchable

`buzz_search_index_lag_seconds` stops when the bulk write succeeds, but
OpenSearch returns a written document in searches only after the index
refreshes. `buzz_search_visibility_seconds` measures what a user waits for:
the time from when the relay began storing the message until a search
returns it. It includes time spent queued, a paused or failing indexer, the
bulk write and the refresh.

A message is sampled only after the indexer writes it, so the metric is
silent while the indexer is paused or stalled. Samples arrive once it
resumes, and their ages then cover the pause. During a pause or stall,
`buzz_search_index_lag_seconds` is the signal.

The relay that holds the indexer lease samples it:

- After a drain pass writes a batch, the first new message the batch indexed
  is offered to a probe. While a probe is running, and until 15 to 30
  seconds (random each time) after the last probe started, further offers
  are dropped, not queued. So at most one probe runs per relay, and samples
  arrive at a steadier rate, at most one every 15 to 30 seconds, rather than
  as fast as messages become searchable.
- The probe runs the same kind of search users run, a non-real-time
  `_search` for that message's id within its community, every 250 ms at
  first, then up to every 2 seconds. It holds no Postgres connection, and its
  failures never fail a drain pass.
- It gives up after 5 minutes. A probe that gives up counts as
  `outcome="timed_out"` and still records the message's age in the
  histogram, so an index that never refreshes raises the p95 instead of
  leaving it without samples.
- The probe stops, unrecorded, when the relay loses the lease or when its
  index is deleted, as when its generation is aborted or retired.
- Only new messages are sampled: the message and its outbox row were written
  by the same transaction and neither has changed since. Backfill, edits,
  deletions, consistency repairs and rows the indexer parked or re-queued
  are not sampled. A row left untouched for a retry, as after a failed bulk
  write, is still sampled once the retry succeeds, and its age covers the
  wait for the retry.
- The start time is the outbox row's `created_at`, taken from the Postgres
  clock when the writing transaction began, not the event's signed
  `created_at`. The age is measured against the Postgres clock, so clock skew
  between relays and Postgres does not distort it.

The histogram has its own buckets, from 0.5 seconds to 10 minutes (0.5, 1, 2,
5, 10, 15, 20, 30, 45, 60, 90, 120, 180, 240, 300, 600), and no community
label. With refresh every 30 seconds, a healthy index records most samples
between 1 and 30 seconds.

Suggested alerts:

- `histogram_quantile(0.95, sum by (le) (rate(buzz_search_visibility_seconds_bucket[15m]))) > 120`:
  new messages take more than 2 minutes to become searchable.
- `sum(increase(buzz_search_visibility_probes_total{outcome="timed_out"}[15m])) > 0`:
  a sampled message was not searchable after 5 minutes. The warning log
  `a sampled message did not become searchable before the probe gave up`
  names the community, event, index and the last search error. A message
  deleted before it became searchable also counts here.
- `sum(increase(buzz_search_visibility_seconds_count[30m])) == 0` while
  `sum(increase(buzz_search_indexed_documents_total{op="write"}[30m])) > 0`:
  the indexer writes documents but nothing is sampled, so the other two
  alerts cannot fire. Backfill and edits write documents that are not
  sampled, so this can also fire during a backfill while nobody posts.

Only the relay that holds the indexer lease samples the lag and depth, every 15 seconds. The exporter drops a gauge that stops updating after `BUZZ_USAGE_METRICS_IDLE_TIMEOUT_SECS`, so a relay that lost the lease stops reporting them, and so does the lease holder while its sample query fails. A missing series is not an empty queue.

When OpenSearch refuses individual documents for good (a mapping error, or a
document that is still too large on its own after splitting an HTTP 413 bulk
request), the indexer sets `parked_at` on those `search_outbox` rows. Whole-
request HTTP 400s are treated as cluster-wide failures and stay queued rather
than parking the queue. Parked rows are left out of normal claims, out of the
active lag and depth gauges, and out of the 2,000-row backfill threshold, so
they do not delay newer messages or pause backfill. A separate rate-limited
pass probes up to 50 parked rows every 60 seconds, re-reading each message's
current state from Postgres; once a retry clears rows, later passes continue
draining parked rows in full batches (500) immediately without waiting a full
interval. If `buzz_search_outbox_parked` or `buzz_search_index_rejected_total`
rises, investigate the rejection and fix the cause: once fixed (or once the
message is edited or deleted), the relay indexes the row on its own and
`buzz_search_outbox_parked` returns to `0`.

## Choosing the search backend

The integer flag `buzz.relay.search.backend` holds one value for the whole relay, so a
relay never serves some communities from one backend and some from the
other:

| Value | Results from | OpenSearch |
| --- | --- | --- |
| `0` (default, and any unknown value) | Postgres | not queried |
| `1` (shadow) | Postgres | runs the same first-page query alongside, for the share set by `buzz.relay.search.shadow-sample-percent`; only compared and measured |
| `2` | OpenSearch | a failed search fails the request; nothing falls back to Postgres |

Move a relay `0` → `1` → `2`, and back to `0` to roll back. With LaunchDarkly
(the `relay` context) a change applies within seconds. The `environment`
provider is read at startup, so a change there takes a restart:

```sh
BUZZ_FEATURE_FLAGS_PROVIDER=environment BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKEND=1 just relay
```

At `1`, the integer flag `buzz.relay.search.shadow-sample-percent` (`0` to
`100`; values outside clamp) sets the share of first-page searches that run
the shadow query. It defaults to `100`, so a relay without a flag provider
shadows every one. The backend flag cannot split traffic itself: every relay
evaluates it for the same `relay` context, so a percentage rollout on it
gives every relay the same value. To ramp shadow load, set the sample percent
low before moving the backend to `1`, then raise it (`1` → `10` → `50` →
`100`) while watching `buzz_search_shadow_comparison_total` and the cluster.
Each search draws on its own, so the percentage holds on every relay. Keep
the sample flag defined while the backend flag is at `1`: a missing or
mistyped sample flag falls back to `100`.

Searches that name a kind other than a message kind (people search) or no
kinds stay on Postgres at every value (`unindexed_kinds`), as do full-text
searches with a `"quoted phrase"`, a `-word` to exclude or `or` between
words (`unsupported_syntax`), which OpenSearch does not read yet.

The backends differ on edited messages: Postgres matches the text a message
was stored with, and the index holds its latest edit. In a multi-word
`SearchMode::Prefix` relevance search, OpenSearch requires every completed word
while treating the last word as optional (`SearchMode::FullText` requires every
word). So shadow overlap drops for searches that touch edited messages or leave
the last word unmatched in prefix mode, and moving to `2` changes their
results. Prefix searches overlap less too: Postgres completes a trailing word
from 3 characters, whereas OpenSearch matches whole words and stems without
prefix expansion.

A new message is searchable on OpenSearch only after the index refreshes:
every 30 seconds on a self-hosted cluster, on its own schedule on
Serverless. Postgres finds it as soon as it is stored.

## Changing the mapping

The index name carries its mapping version (`buzz-messages-v4-g2-<suffix>`),
and each generation keeps the version it was built at. A release that
introduces mapping version N also reads and writes version N-1, so a relay
writes each generation in its own shape and searches whichever is active. A
relay refuses to search or write documents to a generation of any version it
does not support; the active one then sets `buzz_search_index_unavailable`.

To move from version N-1 to N:

1. Deploy the release that adds version N to every relay and to
   `buzz-admin deletions`, and let the rollout finish. Nothing changes yet:
   the active generation is still N-1, and the release serves it. Check that
   every relay runs this release before `start`: a relay still on the older
   one fails its searches once you `promote` (see "Relays from before the
   release" below).
2. Run the [blue/green rebuild](#bluegreen-rebuild-zero-downtime) with that
   release's `buzz-admin`: `start` records the `building` generation at
   version N, the indexer backfills it and writes every live change to both
   generations, each in its own shape, while searches keep reading the N-1
   generation.
3. `promote` the version N generation once its guards pass. Searches switch
   to it within 5 seconds.
4. `retire` the N-1 generation after the drain window.
5. A later release drops version N-1. Ship it only once every deployment has
   promoted and retired. Community deletion, `retire` and `abort` need no
   document shape, so a forgotten N-1 generation can still be purged and
   retired after that release.

**Rolling back.** Before `promote`, run `abort` first, then roll back the
release: an older release ignores a `building` generation it cannot write,
but aborting leaves nothing half built. There is no binary rollback past
`promote`: the active generation is then version N, which an older release
cannot read. Fix forward instead. If the new mapping itself is the problem,
there is one way back, and only while searches can still be served from
Postgres: set `buzz.relay.search.backend` to `0`, roll back the release, and
run [`replace`](#replacing-the-index) with the older release's `buzz-admin`.
It builds a version N-1 generation, and searches run on Postgres until its
backfill finishes.

**New query features wait for `promote`.** While N-1 is active, a search
that needs a field only version N has has no index that can answer it, and no
Postgres fallback. The release that adds version N must not expose such a
feature until N is active; ship it behind a setting turned on after
`promote`, or in a later release.

**Relays from before the release.** Only this runbook enforces "deploy
everywhere first". A relay still on the release before version N skips the
`building` generation while it holds the indexer lease, so that
generation's rows stay queued until an upgraded relay takes the lease.
After `promote`, such a relay fails its searches through OpenSearch and, if
it holds the indexer lease, stops indexing and reports the index
unavailable; rows stay queued, so no write is lost once it is upgraded.

## Known gaps

- **Postgres crash or failover.** The version sequence can hand out values
  again after a Postgres crash or the promotion of an asynchronous replica.
  Rows then stay queued until the sequence passes the versions the index
  holds. If a bulk request sent before the crash also lands after a newer
  write of the same message, the index keeps that message's older text
  until it changes again. The [consistency check](#consistency-check) does
  not compare text, so it does not find this.
- **Writes applied late.** OpenSearch forgets a delete's version after 60
  seconds (`gc_deletes`), so an older write that lands later, such as a
  previous lease holder's bulk request, brings the deleted document back.
  For a deleted community, the deletion drain's late re-sweep removes such
  documents if they land within 15 minutes of the deletion finishing (see
  [Community deletion](#community-deletion)). Otherwise the
  [consistency check](#consistency-check) finds and removes it once it
  samples the message.
- **Lease drop during index replacement.** A new generation has new names,
  so nothing meant for the old index can land in it. But a bulk batch the
  previous lease holder had in flight when the index was replaced can still
  be acknowledged by the old index and its rows cleared, so a change it
  carried after the new generation's backfill read that message reaches only
  the old index, until the message changes again. The
  [consistency check](#consistency-check) finds a message the new index
  lacks or a deleted one it still holds once it samples it, but not an edit.
- **Removed text on disk.** A removed document can no longer be found, but
  its text stays in the index's files until OpenSearch merges them. The
  relay does not force that merge.

In the two cases before this one, a search can match text a message no longer has. Every
hit is re-read from Postgres before it is returned, so that text is never
shown.

## Community deletion

When OpenSearch indexing is enabled, pass the same `BUZZ_OPENSEARCH_URL`
(and basic-auth or AWS SigV4) environment variables to `buzz-admin deletions
drain` / `run`. Community deletion fails closed if the database has a
maintained search index and `BUZZ_OPENSEARCH_URL` is unset. During deletion,
the executor scans and bulk-deletes the community's documents with monotonic
versions, then verifies that zero documents remain after a 90-second settle
window and a second purge pass so late in-flight bulk writes become
searchable before counting. If any documents remain, the executor logs a
warning, records the error on the deletion request, and retries. It purges
and verifies every recorded generation not yet retired, and also every other
index whose name matches `buzz-messages-v*`, such as one a relay from before
generations created again. It deletes from such an index through an alias
of its own, `<index>-purge`, which it attaches first. It lists indexes with
`GET _cat/indices`, since OpenSearch Serverless refuses a wildcard in an
index path; if the cluster cannot list them, the step fails and retries. A
recorded generation whose index was created again without its write alias
cannot be purged: deletions retry until an operator replaces and retires it.
Each bulk delete that removes documents counts as progress, so a large
community whose purge keeps timing out part-way is retried rather than
blocked after eight attempts.

A timed-out indexer bulk request that OpenSearch applies after that
verification would bring documents back, and nothing else removes them. So
once a request has been `retention_pending` for 15 minutes, the next drain
purges the community's documents once more and records the count, including
documents deleted by a failed attempt, in the request's `search_index_resweep`
checkpoint (`buzz-admin deletions inspect`). This runs once per request, after
any other drain work, and also covers requests that finished before the
re-sweep existed. A failed re-sweep is recorded on that checkpoint, never
blocks the request, and is retried by a later drain; the drain still tries
every other due request and then exits non-zero. A re-sweep that removes
documents logs `community deletion search re-sweep removed documents written
after verification` at warn level. Alert on that line: the drain exports no
metrics.

The re-sweep narrows the gap but does not close it. The indexer's 60-second
bulk timeout bounds how long it waits for a response, not how long OpenSearch
keeps the request queued. A write OpenSearch applies after the re-sweep stays
in the index.

## Local run

Start the relay with local OpenSearch in one command (auto-starts the
`buzz-opensearch` container, waits for health, and sets
`BUZZ_OPENSEARCH_URL=http://localhost:9200`):

```sh
just search=1 relay
```

Or uncomment `BUZZ_OPENSEARCH_URL=http://localhost:9200` in `.env` —
`just relay` will then start `buzz-opensearch` automatically.

Inspect the index or run the full Postgres + OpenSearch search test suite:

```sh
curl -s 'localhost:9200/buzz-messages/_search?pretty'
just test-search              # runs Postgres FTS + OpenSearch tests
just test-search -E 'binary(/^postgres_opensearch_/)'
```

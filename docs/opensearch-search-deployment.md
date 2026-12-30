# OpenSearch message index deployment

With `BUZZ_OPENSEARCH_URL` set, the relay keeps an OpenSearch index of
messages up to date through the `search_outbox` table, and backfills the
messages stored before it was set. Searches run on Postgres unless the
`buzz.relay.search.backend` flag says otherwise. Local development and CI are
tested against the OpenSearch image pinned in `docker-compose.yml`.

The relay supports a self-hosted OpenSearch cluster and an Amazon
OpenSearch Service domain. It does not support Amazon OpenSearch
Serverless: `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE=aoss` stops it at startup.

A new deployment's index stores the text of every message, direct messages
included. Read
[Security](#security) and restrict cluster and snapshot access before you
deploy.

| Variable | Meaning |
| --- | --- |
| `BUZZ_OPENSEARCH_URL` | HTTP(S) cluster URL without credentials, query or fragment. Unset turns indexing off. |
| `BUZZ_OPENSEARCH_USERNAME`, `BUZZ_OPENSEARCH_PASSWORD` | Optional basic auth. Set both or neither. |
| `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE` | Optional AWS SigV4 request signing for an Amazon OpenSearch Service domain: `es` is the only accepted value. Unset turns signing off. Not combined with basic auth. |
| `BUZZ_OPENSEARCH_AWS_REGION` | Region to sign for. Defaults to `AWS_REGION`, then `AWS_DEFAULT_REGION`. Signing needs one of them. Set without `BUZZ_OPENSEARCH_AWS_SIGV4_SERVICE`, it stops the relay at startup, so unset both to turn signing off. |
| `BUZZ_OPENSEARCH_INDEX_SHARDS` | `index.number_of_shards` of each index the relay creates: a positive integer. Unset leaves the cluster's default. See [Index settings](#index-settings). |
| `BUZZ_OPENSEARCH_INDEX_REPLICAS` | `index.number_of_replicas` of each index the relay creates: a non-negative integer. Unset leaves the cluster's default. |
| `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL` | `index.refresh_interval` of each index the relay creates: a positive OpenSearch time value such as `30s`, `1s` or `500ms`; `-1` and zero are refused. Default `30s`. |
| `BUZZ_SEARCH_INDEXER_WORKERS` | Indexer workers on the relay that holds the lease: 1 to 32, default 1. Each holds one connection, in an open transaction, for the length of a bulk request. The connections come from the indexer's own writer pool, not `BUZZ_DB_POOL_SIZE`, so a slow cluster never takes connections from serving writes. That pool allows the workers plus two (the lease holder's other queries and the outbox depth sampler) and opens connections only on the relay that holds the lease. A relay that loses the lease keeps its idle ones until the pool's reaper finds them older than `BUZZ_DB_MAX_LIFETIME_SECS` or idle for 10 minutes; the reaper runs every `BUZZ_DB_MAX_LIFETIME_SECS` or every 10 minutes, whichever is shorter, so with the default 300-second lifetime they close within about 10 minutes. Budget Postgres `max_connections` for up to that many writer connections beyond `BUZZ_DB_POOL_SIZE` on the lease holder, and on the previous one until its connections close. The `buzz.relay.search.indexer-workers` flag can lower the count while the relay runs, never raise it ([Controlling the indexer at runtime](#controlling-the-indexer-at-runtime)). |
| `BUZZ_SEARCH_INDEXER_BATCH_SIZE` | Outbox rows claimed per worker batch (and keys queued per backfill step): 1 to 10,000, default 2,000. Larger batches cut per-batch transaction and bulk round-trip overhead during backfills and scale the backfill outbox bound (`max(4 × batch_size, 2 × workers × batch_size)`). Batches larger than 8 MiB are automatically split into multiple HTTP bulk requests (staying under AWS's 10 MiB limit on small domains); bulk requests that do not finish within the write budget (60 seconds, or three quarters of `BUZZ_DB_IDLE_TXN_TIMEOUT_MS`) leave their rows queued for the next batch. |

## AWS request signing

With signing on, the relay takes credentials from the standard AWS chain:
environment variables, the shared profile, a web identity token, then the
container or instance role. It reloads them before they expire, and static
keys every 15 minutes, so role credentials and a key changed in the shared
profile are picked up without a restart. The identity needs HTTP access to
the domain.

When the cluster refuses a call, the relay's error names the call, such
as `alias_get` or `bulk`, and the action the refusal names, such as
`indices:admin/aliases/get` (fine-grained access control) or `es:ESHttpGet`
(an IAM policy): grant that action. The rest of the refusal, including the
user it names, is not logged.

When a credential load fails, the relay logs only the kind of error. For
the cause, add `aws_config=warn` to `RUST_LOG`. That output can include what a
`credential_process` helper printed, so make sure the helper prints no
secrets. A helper should also bound its own run time: the relay gives up on a
load that takes too long but does not stop a helper that hangs.

## Index settings

The mapping (analysis and fields) is part of the release and the same in
every deployment. Three index settings depend on the cluster instead, so they
come from the relay's environment and are added to the request that creates
an index:

| Setting | Variable | Unset |
| --- | --- | --- |
| `number_of_shards` | `BUZZ_OPENSEARCH_INDEX_SHARDS` | left out: the cluster's default |
| `number_of_replicas` | `BUZZ_OPENSEARCH_INDEX_REPLICAS` | left out: the cluster's default |
| `refresh_interval` | `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL` | `30s` |

With none set, the relay creates the same index it always has. Empty values
count as unset. An invalid value, or any of them without
`BUZZ_OPENSEARCH_URL`, stops the relay at startup. The relay that holds the
indexer lease creates each new generation, including one an operator
recorded with `buzz-admin search-index start` or `replace`, so set the same
values on every relay.

Choosing values:

- **Shards** are fixed when an index is created. Set them before the first
  index is built, or before the generation that should have them. Managed
  services can default to a different shard count than upstream OpenSearch,
  and cluster settings do not always report it, so check what an index the
  cluster already created got (`GET /<index>/_settings`) rather than assume
  it.
- **Replicas** follow the cluster's layout: `0` on a single node, where `1`
  can never be assigned and leaves the index yellow; `1` across two
  availability zones; `2` across three zones with a standby zone.
- **Refresh interval** bounds how long a new message takes to become
  searchable. Shorter intervals cost the cluster more work per write. It
  must be positive: OpenSearch takes `-1` (or zero) to turn periodic refresh
  off, but the relay never changes the setting after it creates an index, so
  a generation created that way would never make new messages searchable.
  To turn refresh off for a bulk load, set it on the live index with
  `PUT /<index>/_settings` (`{"index": {"refresh_interval": "-1"}}`) and set
  it back when the load is done.

The relay applies these settings only when it creates an index and never
reads or changes the settings of a live one; changing a variable affects the
next generation only. To change a live index:

- `refresh_interval` and `number_of_replicas`: set them on the index with
  `PUT /<index>/_settings`, for example
  `{"index": {"number_of_replicas": 1}}`, and set the variables to match so
  the next generation gets them too.
- `number_of_shards`: set the variable on every relay, then build a new
  generation with the [blue/green rebuild](#bluegreen-rebuild-zero-downtime).

## Security

The index holds the words of every indexed message, direct messages
included, so anyone who can query the cluster can search them. The newest
mapping also keeps each message's text in the document's `_source`, so
anyone with read access to the cluster can read every message verbatim, as
it was last written, not only match its terms. That includes:

- roles or users allowed to query the cluster or its `buzz-*` indexes;
- dashboard users of the cluster;
- operator tools that reach the cluster, such as `buzz-admin`.

Limit cluster access to the relays and the operator tools that need it.

Cluster snapshots include `_source`, so a snapshot keeps the text of every
message the index held when it was taken. A message deleted later stays
readable in every snapshot taken before, until those snapshots expire.
Restrict who can read or restore snapshots, and set snapshot retention with
that in mind.

A removed document's text also stays in the index's segment files until
OpenSearch merges them (see "Removed text on disk" in
[Known gaps](#known-gaps)).

A new deployment starts at the newest mapping version with no operator
step, so restrict cluster and snapshot access before the first deploy with
`BUZZ_OPENSEARCH_URL`. An existing deployment whose index was built before
the text was kept gets it when it moves to a newer mapping version
([Changing the mapping](#changing-the-mapping)); restrict access before
running `buzz-admin search-index start` or `replace` with a release that
builds one. `buzz-admin search-index list` shows the mapping version of each
generation, and the comment on `MAPPING_VERSION` in
`crates/buzz-search/src/opensearch.rs` lists what each version changed,
including the one that began keeping the text.

The text is stored so that an index can be copied (`_reindex`) or updated
in place (`_update_by_query`) from its own documents, which both read
`_source`. Storing it grows the index by about the size of the compressed
message text. Searches never ask for it, and the relay re-reads every hit
from Postgres.

## Rollout order

Before the first step, restrict cluster and snapshot access as
[Security](#security) describes: the first index holds message text.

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
   Under LaunchDarkly the lease holder indexes nothing until the provider
   has delivered its flags, so a relay that starts while LaunchDarkly is
   unreachable does not index on the flag's default.

If a relay without the setting ran after the backfill started, wait until
every relay has it, then replace the index while searches run on
Postgres ([Replacing the index](#replacing-the-index)). The relay creates the
new generation and backfills every community into it. Running `DELETE FROM search_backfill` without replacing
the index is not enough: the backfill reads only live messages, so it would leave the
documents of messages deleted in the meantime. Deleting one community's row
backfills that community again.

### Index generations

Each index the relay creates is a numbered generation, recorded in the
deployment-wide `search_index_generations` table: generation `N` is an
index `buzz-messages-v<V>-gN-<suffix>`, written only through its own alias
`buzz-messages-v<V>-gN-<suffix>-write`. The suffix is random, so neither name
is ever reused, not even when a Postgres restore hands out a generation
number again while the cluster kept that generation's index. A cluster that
still resolves a deleted index's name for a while never sends a write meant
for the new index to the old one. The indexer
clears a queued row only when the cluster answers that the document landed
in the active generation's index; any other answer keeps the row queued and
counts `buzz_search_index_misrouted_total`. Searches read the active
generation's index by name, checking the table at most every 5 seconds.
Backfill progress records the generation it was made for, so a new
generation backfills every community without clearing the old progress.
`V` is the mapping version the generation was recorded at, not the newest
one this release builds, so it differs between generations recorded by
different releases. `buzz-admin search-index list`
shows each generation's `mapping_version` and index name. The versions a
release builds and supports are `MAPPING_VERSION` in
`crates/buzz-search/src/opensearch.rs` and `SUPPORTED_MAPPING_VERSIONS` in
`crates/buzz-search/src/opensearch/mapping.rs`. Once a `building`
generation's index is created, the alias `buzz-messages` points at both its
index and the active one.

With no generation recorded, the first relay to hold the indexer lease
records generation 1 at its newest mapping version, creates its index and
backfills every community. Until generation 1 is recorded, a search sent to
OpenSearch fails. The lease holder also creates a generation an operator
recorded with `buzz-admin search-index start` or `replace`.
Nothing else changes generations: when the active generation's index is
missing, or present without its write alias (created again under its old
name by something else), the lease holder never recreates or replaces it. Each
pass logs an error, sets `buzz_search_index_unavailable` to `1`, and leaves
the rows queued until an operator replaces the index.

The recorded index names carry the index prefix. A relay whose configured
prefix differs from the recorded generation's refuses to index or search
through OpenSearch and logs why: restore the prefix, or delete that index
and its `search_index_generations` rows to start over under the new one.

Every index also carries the alias `buzz-messages`, which the relay never
reads. A relay from a release before index generations wrote through that
alias, so one still running refuses to index once the alias points at a
generation's index, instead of creating an index of its own.

The relay does not take over an index created by a release before index
generations: with no generation recorded, it builds generation 1 from
Postgres as above and leaves the old index in place. Upgrade such a
deployment through a release that records its index as generation 1, or
keep searches on Postgres until the new generation's backfill completes and
then delete the old index.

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
   The indexer lease holder creates the `building` index, backfills every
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
   `buzz-admin search-index retire --generation <B>`.) A community created
   after `start` that the build's backfill had not reached has no
   `search_backfill` row to restore, so `active` backfills it after the
   abort; `start` refuses until that finishes.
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
   The indexer lease holder creates the new index and backfills every
   community into it.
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

### Moving to another cluster

The recorded generation outlives the cluster its index was on. Relays pointed
at an empty cluster do not create that index there: the indexer finds it
missing, logs that it is gone, sets `buzz_search_index_unavailable` to `1`
and leaves rows queued until an operator replaces the generation.
`buzz-admin search-index list` reads only Postgres, so meanwhile it still
shows the generation created and its backfill complete.

1. Set `buzz.relay.search.backend` to `0`.
2. Run `buzz-admin search-index list`. If a generation is `building`, abort
   it while `buzz-admin` still reaches the old cluster.
3. Point every relay, `buzz-admin deletions` and your own `buzz-admin` at the
   new cluster, and wait until no relay with the old settings is running. One
   that still holds the indexer lease would create the next generation's
   index on the old cluster.
4. If the list in step 2 showed an active generation with
   `"created": true`, its index was on the old cluster: replace it, as steps
   2 and 3 of [Replacing the index](#replacing-the-index) describe. Otherwise
   the indexer creates the index on the new cluster itself. Do not decide
   this from `buzz_search_index_unavailable`: it turns `1` only when the
   relay reaches the cluster and finds the index missing, and stays `0`
   while the cluster refuses the relay's requests.
5. Wait for the backfill and the outbox, as step 4 there describes. Those
   numbers come from Postgres, so they do not show that relays can read the
   new cluster. Set `buzz.relay.search.backend` to `1`, search for a message
   you know is stored, and check that
   `buzz_search_shadow_comparison_total` counts it as `both_hits` and that
   `os_failed` does not rise. Then set `buzz.relay.search.backend` back.
6. Retire the replaced generation, if there is one. The new cluster never
   held its index, which counts as gone, so this only marks it `retired`.
7. Delete the old cluster, or its message indexes. It still holds message
   text, and neither `retire` nor community deletion reaches it any more.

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

The index stores message text, so cluster and snapshot access is access to
every message; see [Security](#security). The
relay does not copy indexes yet: every rebuild still reads Postgres. A copy
made with `_reindex` carries over whatever the old index has wrong, such as
an edit missed during a rebuild or a delete that landed late, so a
copy-based rebuild would need to end with a check against Postgres and is
not equivalent to a rebuild from Postgres.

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
flags mean the defaults. Until the `launchdarkly` provider has initialized
(it has not yet delivered flag data, as when LaunchDarkly or its Relay Proxy
is unreachable at startup), the lease holder treats indexing as paused
whatever the flags' defaults say, and starts on the first read that allows
indexing; `buzz_feature_flags_ready` reads `0` meanwhile. Once initialized,
LaunchDarkly keeps serving its last-known values through an outage. A
provider that panics leaves the settings from the last read in force, and a
panic before any read leaves indexing paused. The `static` provider is
ready at startup, so with it the env values and defaults apply at once; env
values are read only at startup.

| Setting (env) | Default | Effect |
| --- | --- | --- |
| `buzz.relay.search.indexer-workers` (`BUZZ_SEARCH_INDEXER_WORKER_LIMIT`) | `0` | A positive value sets the drain workers, clamped to `BUZZ_SEARCH_INDEXER_WORKERS`. `0`, a negative value or no value means `BUZZ_SEARCH_INDEXER_WORKERS`. It also scales the backfill bound (two batches queued per worker) and each batch's share of a community's queue. |
| `buzz.relay.search.backfill-enabled` (`BUZZ_SEARCH_BACKFILL_ENABLED`) | `true` | `false` pauses backfill. |
| `buzz.relay.search.indexer-enabled` (`BUZZ_SEARCH_INDEXER_ENABLED`) | `true` | `false` pauses all indexing. Indexing is also paused while the `launchdarkly` provider has not initialized; it resumes on the first read of `true` (or of no value) once it has. |

`BUZZ_SEARCH_INDEXER_WORKERS` stays the ceiling because the indexer's pool is
sized from it. To ramp throughput without restarts, deploy with a high
ceiling (up to 32, after budgeting the connections above) and
`buzz.relay.search.indexer-workers` at `1`, then raise the flag step by step
while you watch `buzz_search_indexed_documents_total` (and
`buzz_search_building_indexed_documents_total` during a build), the cluster's load and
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

**Indexing paused** (the flag is `false`, or the `launchdarkly` provider
has not initialized). The lease holder sends nothing to OpenSearch: no index
check or creation (a deployment with no index yet gets none), no
backfill, drain or parked retry. It keeps the lease, so no other relay takes
over, and checks the lease and the flags every poll. Writes keep queueing in
`search_outbox`; nothing is lost, and the queue drains once the flag is back
on, at the first pass that reads `true` from an initialized provider.
Removing an individually deleted message, or an edited message's old text,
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

## What to watch

| Metric | Act when |
| --- | --- |
| `buzz_search_index_lag_seconds` | It keeps growing: the indexer is failing or too slow. Measures active (`parked_at IS NULL`) rows only. After an outage it stays up for up to a minute. Only the indexer lease holder samples it; a relay that loses the lease sets it to `0`, so read it with `max` across relays. |
| `buzz_search_visibility_seconds` | Its p95 stays above 2 minutes: new messages take too long to show up in search. A sampled histogram of the time from when the relay began storing a message until a search returns it, refresh included ([below](#time-to-searchable)). It has no samples while the indexer is paused or stalled; watch `buzz_search_index_lag_seconds` then. |
| `buzz_search_visibility_probes_total` | `outcome="timed_out"` rises: a sampled message was not searchable 5 minutes after it was written. `outcome="visible"` counts the probes that succeeded. |
| `buzz_search_outbox_depth` | It keeps growing, as with the lag. Active (`parked_at IS NULL`) rows counted up to 100,000, including rows tagged for a `building` generation: while a build is skipped it grows with `buzz_search_building_outbox_depth` even though `active` indexing is healthy. Only the indexer lease holder samples it; a relay that loses the lease sets it to `0`. |
| `buzz_search_building_outbox_depth` | It keeps growing while a blue/green build is not progressing. It counts the unparked `search_outbox` rows tagged for the `building` generation, live writes and backfill rows alike, and the indexer lease holder samples it after each drain (and while indexing is paused). A healthy build writes those rows in the same pass that queues them, so it reads `0` even while a backfill writes many documents; a value that clears on the next pass means that pass spent its drain budget. It does not show build progress: watch `buzz_search_building_indexed_documents_total` for that. It rises and stays up only while `building` is skipped (not created, backing off, or broken) or its writes fail. If it keeps growing, fix the `building` index or run `buzz-admin search-index abort --generation <B>`, which retires the generation so claims drop its rows. `0` when no build exists; only the indexer lease holder sets it. |
| `buzz_search_building_indexed_documents_total` | It stays flat during a blue/green build while `buzz_search_backfill_queued_total` or live traffic rises: `building` is not being written. Counts documents written (`op="write"`) to and removed (`op="remove"`) from the `building` generation's index; its rate is the build's write throughput. `buzz_search_indexed_documents_total` counts the `active` generation only, so a dual-written document is counted once in each and summing either by `op` never counts it twice. Sum it across relays. With no build running it does not move. |
| `buzz_search_outbox_parked` | Above `0` for a community: OpenSearch refused those documents for good and the indexer parked their outbox rows. |
| `buzz_search_index_rejected_total` | It rises steadily: the cluster refuses those documents for good (including rate-limited retries of parked rows). |
| `buzz_search_index_version_conflicts_total` | It is not zero: the version sequence handed out values again (below). |
| `buzz_search_index_unavailable` | It is `1` for more than a few minutes: the active generation's index is gone, was created again without its write alias, has a write alias that points at another index, or has a mapping version this relay does not support, so nothing is indexed and `buzz_search_outbox_depth` grows. The relay's error log names the index. [Replace the index](#replacing-the-index). Only the indexer lease holder sets it, and a relay that loses the lease sets it to `0`. |
| `buzz_search_index_misrouted_total` | It is not zero: the cluster acknowledged writes in an index other than the active generation's. Their rows stay queued and are retried on every pass, so a steady rise stops indexing and grows `buzz_search_outbox_depth`. A short burst after an index is replaced is expected. If it keeps rising, check that the active generation's write alias points only at its index (`GET _alias/<index>-write`) and that the cluster's bulk responses name the physical index in `_index`. If they do not, set `buzz.relay.search.backend` to `0` and turn indexing off until that is fixed. |
| `buzz_search_backfill_remaining_communities` | It is the number of communities with stored messages not yet queued; `0` means every stored message is queued, not yet indexed. Move searches to OpenSearch once it is `0`, active `search_outbox` rows (`parked_at IS NULL`) have emptied, and `buzz_search_outbox_parked` is `0` (or any parked rows are understood). Right after a replacement it still describes the old generation, so check the new one with `buzz-admin search-index list` instead. Only the relay that holds the indexer lease sets it, once a pass; a relay that lost the lease stops reporting it after `BUZZ_USAGE_METRICS_IDLE_TIMEOUT_SECS`, so until then two relays may report it: read the largest (`max`). A missing series is not `0`. |
| `buzz_search_backfill_cursor_timestamp` | While a community backfills: the creation time, in Unix seconds, of the oldest message queued so far in that community. It falls toward the community's oldest message, so its slope gives an ETA while `buzz_search_backfill_remaining_communities` stays flat on one large community. For the endpoint, find the community with `SELECT community_id FROM search_backfill WHERE completed_at IS NULL AND cursor_created_at IS NOT NULL`, then read `SELECT min(created_at) FROM events WHERE community_id = '<id>' AND deleted_at IS NULL AND kind IN (<kinds>)`, where `<kinds>` are the searchable kinds the backfill visits, listed in `SEARCHABLE_KINDS` in `crates/buzz-db/src/store/search_outbox.rs`. It reads `0` once that community's backfill completes. Only the indexer lease holder sets it, after each backfill step; a relay that loses the lease sets it to `0`. A missing series means no backfill step ran within `BUZZ_USAGE_METRICS_IDLE_TIMEOUT_SECS`. |
| `buzz_search_shadow_comparison_total` | In shadow mode: counts each comparison by `outcome` (`both_hits`, `both_empty`, `pg_only`, `os_only`, `pg_failed`, `os_failed`, `os_timeout`), `mode` (`fulltext`, `prefix`), and `sort` (`relevance`, `newest`). Watch `outcome="pg_only"` (Postgres found hits, OpenSearch returned none) and `os_failed` / `os_timeout`; triage anomalies via the [`"search shadow comparison"` log line](#reading-the-shadow-log-line). |
| `buzz_search_shadow_overlap_ratio` | In shadow mode: the share of the top 10 hits both backends returned, labeled by `mode` and `sort`. `sort="newest"` should stay near `1.0` outside refresh lag and edited messages. |
| `buzz_search_requests_total{backend="opensearch", outcome="error"}` | It rises: at `2` each one is a failed search. `outcome="timeout"` counts the searches that ran out of time apart. |
| `buzz_search_opensearch_skipped_total` | Searches at `1` or `2` that ran on Postgres anyway, by `reason`. `unindexed_kinds` is a search naming a kind the index does not hold (people search) or no kinds, and `unsupported_syntax` a full-text search with a `"phrase"`, a `-word` exclusion or `or`, which the index does not parse yet. `shadow_busy` rising means shadows are being dropped because 32 are already in flight. `shadow_sampled_out` counts first-page shadow-eligible searches at `1` left unshadowed by `buzz.relay.search.shadow-sample-percent`; searches skipped as `unindexed_kinds` or `unsupported_syntax` keep those reasons. |
| `buzz_setting_rejected_total{key="buzz.relay.search.backend"}` | It is not zero: the provider holds a value other than `0`, `1` or `2`; the relay uses the env value or the default instead. |
| `buzz_search_indexer_workers` | The drain workers in effect: `BUZZ_SEARCH_INDEXER_WORKERS`, lowered by `buzz.relay.search.indexer-workers`. Plot it beside `buzz_search_indexed_documents_total`. It reports the setting even while indexing is paused. |
| `buzz_search_indexer_enabled` | It is `0` for longer than intended: `buzz.relay.search.indexer-enabled` pauses all indexing, and the queue grows. |
| `buzz_search_backfill_enabled` | It is `0` for longer than intended: `buzz.relay.search.backfill-enabled` pauses backfill. |

Only the indexer lease holder sets the last three, every pass and every
poll while paused; a relay that loses the lease sets them to `0`, and other
relays never set them. Read them with `max` across relays; with `max`,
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
- It gives up after 5 minutes, and starts no search after that. A probe
  that gives up counts as `outcome="timed_out"` and still records the
  message's age in the histogram, so an index that never refreshes raises
  the p95 instead of leaving it without samples.
- The probe stops, unrecorded, when the relay finds it has lost the lease,
  when indexing is paused, at the first pass after a promote or replace
  makes another generation active, or when its index is deleted, as when
  its generation is aborted or retired.
- Only new messages are sampled: the message and its outbox row were written
  by the same transaction and neither has changed since. Backfill, edits,
  deletions and rows the indexer parked or re-queued are not sampled. A row left untouched for a retry, as after a failed bulk
  write, is still sampled once the retry succeeds, and its age covers the
  wait for the retry.
- The start time is the outbox row's `created_at`, taken from the Postgres
  clock when the writing transaction began, not the event's signed
  `created_at`. The age is measured against the Postgres clock, so clock skew
  between relays and Postgres does not distort it.

The histogram has its own buckets, from 0.5 seconds to 10 minutes (0.5, 1, 2,
5, 10, 15, 20, 30, 45, 60, 90, 120, 180, 240, 300, 600), and no community
label. The index refreshes every `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL`
(default `30s`, see [Index settings](#index-settings)), so with the default a
healthy index records most samples between 1 and 30 seconds; with another
interval, most samples fall between 1 second and that interval. The 2-minute
alert below assumes the default: with an interval above 2 minutes it would
fire even on a healthy index, so raise its threshold to well above the
interval. With an interval near or above 5 minutes, probes that start just
after a refresh give up before the next one and count as `timed_out`, so the
timed-out alert fires too.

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
active lag and depth gauges, and out of the backfill outbox threshold, so
they do not delay newer messages or pause backfill. A separate rate-limited
pass probes up to 50 parked rows every 60 seconds, re-reading each message's
current state from Postgres; once a retry clears rows, later passes continue
draining parked rows in full batches (`BUZZ_SEARCH_INDEXER_BATCH_SIZE`,
default 2,000) immediately without waiting a full interval. If `buzz_search_outbox_parked` or `buzz_search_index_rejected_total`
rises, investigate the rejection and fix the cause: once fixed (or once the
message is edited or deleted), the relay indexes the row on its own and
`buzz_search_outbox_parked` returns to `0`.

## Choosing the search backend

The integer flag `buzz.relay.search.backend` (env `BUZZ_SEARCH_BACKEND`, which also takes `postgres`, `shadow` or `opensearch`) holds one value for the whole relay, so a
relay never serves some communities from one backend and some from the
other:

| Value | Results from | OpenSearch |
| --- | --- | --- |
| `0` (default) | Postgres | not queried |
| `1` (shadow) | Postgres | runs the same first-page query alongside, for the share set by `buzz.relay.search.shadow-sample-percent`; only compared and measured |
| `2` | OpenSearch | a failed search fails the request; nothing falls back to Postgres |

Move a relay `0` → `1` → `2`, and back to `0` to roll back. With LaunchDarkly
(the `relay` context) a change applies within seconds. Without a provider the
env var is read at startup, so a change there takes a restart:

```sh
BUZZ_SEARCH_BACKEND=1 just relay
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
every `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL` (default 30 seconds).
Postgres finds it as soon as it is stored.

### Reading the shadow log line

At `1`, each shadowed search logs one `"search shadow comparison"` line. It
holds event ids, counts and times, and never the query text, an author or the
searcher. Beside the outcome, sizes and latencies it has:

| Field | What it holds |
| --- | --- |
| `per_page` | The page size OpenSearch was asked for, after clamping. `recall_at_page` depends on it, so compare like with like. |
| `filters` | Which of `authors`, `from` and `date_range` the search set, by name only, or `none`. |
| `index_name` | The physical index the shadow searched. Look a missed id up in this one: another may be active by now. |
| `searched_at` | When the shadow search started. |

The line names the Postgres top-10 hits that OpenSearch's page lacks when
OpenSearch found nothing, when a `newest` search's overlap is below 1, and
when a `fulltext`/`relevance` search's `recall_at_page` is below 1. A
`prefix`/`relevance` search with hits on both sides names none, because the
backends differ there by design. So a line with ids can have the outcome
`both_hits`: filter on `outcome` to count `pg_only` searches.

Before logging ids, the relay asks the same index about them in one more
search, and puts each id in one list, comma-joined in Postgres' order:

| Field | The missed messages that |
| --- | --- |
| `pg_unindexed_ids` | no search could find: never indexed, or not refreshed yet. |
| `pg_filter_mismatch_ids` | are indexed but fail the search's filters: a filter field in the index is out of date. The filters here include the channels and kinds searched, which `filters` does not name. |
| `pg_unmatched_ids` | pass the filters but do not match the text, for example after an edit. |
| `pg_late_ids` | match and belong on the page OpenSearch returned, so they became searchable just after the search. |
| `pg_only_ids` | match, and may have ranked below the page. When the check did not run, every missed message. |

`pg_only_check` says whether that search ran: `ok`, `skipped` (no shadow slot
was free, or less than 100 ms was left of the shadow search's 2 seconds) or
`failed`, with the kind of error in `pg_only_check_error`. After `skipped` and
`failed`, `pg_only_ids` holds every missed message and says nothing about the
cause. The check takes a slot like a shadow search but is not counted in
`buzz_search_requests_total` or `buzz_search_duration_seconds`.
`min_pg_only_age_secs` is the age of the newest missed message when the search
started, whatever its list; a few seconds suggests refresh lag.

### Triaging missed messages

`buzz-admin search-index lookup` prints what Postgres and one index hold now
for up to 100 messages. It changes nothing and prints no message text:

```bash
buzz-admin search-index lookup --index <index_name> <community-id> <event-id>...
```

Without `--index` it looks in the active index, and refuses while none is
recorded. For each message it prints:

- **`postgres`**: `live`, `deleted` or `absent`, with when the relay received
  and deleted it, the times of its latest live edit, and when an edit of it was
  last stored or deleted (`last_edit_activity`). That last time leaves out a
  deleted edit whose `e` tag mixes upper and lower case.
- **`outbox`**: whether an index update is `pending` or `parked`.
- **`index`**: `present`, with the names of the fields that are out of date
  (`stale_fields`); `missing`, when a complete search did not see it; or
  `error`, when the index could not answer. An error never means missing.

`index_state` says whether the index still takes writes. One that is
`retiring` does not, so a message it lacks may be in its replacement; one that
is `retired` is gone, and only Postgres answers. The lookup reads the primary
database, so do not run it in a tight loop.

`scripts/triage-search-shadow.mjs` runs the lookup for every missed id in a
set of shadow lines and gives each a cause. It reads the relay's JSON log
lines on stdin and ignores others. Put the command that reaches `buzz-admin`
in your deployment after `--`:

```bash
node scripts/triage-search-shadow.mjs -- buzz-admin < shadow-lines.jsonl > report.json
```

Run it about every 15 minutes while you evaluate OpenSearch. Give each run the
lines since the last run's end, up to a few minutes ago: at 12:15 the lines
from 11:57 to 12:12, at 12:30 the ones from 12:12 to 12:27. The delay must
exceed the freshness target (2 minutes, or `--freshness-secs`), and each run
must start where the last one ended, or lines are skipped. Run later, an edit,
an owner link or a rebuild may have repaired the document, and what was lag can
no longer be confirmed. The report counts causes by query shape and by the list
the shadow line put the id in, and has an entry for each id:

| Cause | Meaning |
| --- | --- |
| `confirmed_lag` | New at the search, and now in the same index with no edit stored or deleted since. One from `pg_unindexed_ids` also has no field out of date that the search filters by. |
| `missing` | Not indexed at the search, and either still absent or too old then to be lag. One repaired since still counts. |
| `parked` | An index update failed and is parked. |
| `stale_filter_field` | The index held an out-of-date field that the search filters by. The reason names the ones still out of date. |
| `edited` | Edited longer than the freshness target before the search, so OpenSearch searched the newer text and Postgres the first one. Inferred: neither text is read. |
| `text_difference` | Everything but the text is ruled out, so the backends match its words differently. Inferred: the query is not logged. |
| `deleted` | Deleted since the search. |
| `past_page` | Matched, and may rank below OpenSearch's page. Not looked up. |
| `not_sampled` | Over the 20 unmatched messages looked up per kind of search where they gate nothing. |
| `unresolved` | None of the above could be shown. The reason says why. Never count it as explained. |

An imported message counts as old from the start, because its receive time is
its original date. One searched before its import is indexed is therefore
`missing`, not lag.

The script exits 1, with its ids `unresolved`, when a lookup fails, answers for
another community or index, or answers in part. It also exits 1 when the index
could not answer, unless that index is `retired`, and when it was given no
shadow line. It names a failure only by kind, because what the command printed may
name an operator: run the lookup yourself to see the rest.

It exits 1 too when the shadow lines are not the whole evidence, and counts
those under `incomplete` for each query shape. `short_lines` name fewer
messages than `postgres_hits` and `recall_at_page` say were missed, and
`unnamed_ids` is how many they leave out. `uncounted_lines` lack those numbers.
A `prefix`/`relevance` search with hits on both sides names none by design and
counts as neither. Relays from before the id lists log short lines, and still
older ones uncounted lines, so expect them while a rollout is under way. An
empty `missed` then does not mean that nothing was missed.

A search that failed or timed out says nothing about misses either. `outcomes`
counts them for each query shape and stderr names them. The script exits 1 for
them only when no search in the run gave an answer to compare.

## Changing the mapping

The index name carries its mapping version (see
[Index generations](#index-generations)), and each generation keeps the version it was built at. A release that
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
   retired after that release. A relay of that release refuses to start
   while the active generation is still version N-1, or any version older
   than the oldest it supports: it logs the index, its version, the
   versions it supports and the way out, and exits, so a rolling update
   stops at its first new pod while the old pods keep serving.

**Versions.** This guide names no version numbers; read them from the
release you run:

- The version a release builds is `MAPPING_VERSION` in
  `crates/buzz-search/src/opensearch.rs`. Its comment lists what each
  version changed.
- The versions a release reads and writes are `SUPPORTED_MAPPING_VERSIONS`
  in `crates/buzz-search/src/opensearch/mapping.rs`.
- The version of each recorded generation is in
  `buzz-admin search-index list`.

Before moving to a version, read what it changes. One that changes what the
index stores, as keeping the message text in `_source` did, changes who can
read messages: see [Security](#security) first.

A deployment keeps searching and indexing its active generation after
upgrading, and changes nothing on its own. Move it to the newer version with
the steps above. A new deployment starts at the newest version.

**Rolling back.** Before `promote`, run `abort` first, then roll back the
release: an older release ignores a `building` generation it cannot write,
but aborting leaves nothing half built. The older release cannot run
migrations against a database the newer one has migrated: with
`BUZZ_AUTO_MIGRATE` on, the relay stops at startup ("was previously applied
but is missing in the resolved migrations"), and so does its
`buzz-admin migrate`. Turn `BUZZ_AUTO_MIGRATE` off for the rolled-back
relays; they then run on the newer schema. There is no binary rollback past
`promote`: the active generation is then version N, which an older release
cannot read. Fix forward instead. If the new mapping itself is the problem,
there is one way back, and only while searches can still be served from
Postgres: set `buzz.relay.search.backend` to `0`, roll back the release, and
run [`replace`](#replacing-the-index) with the older release's `buzz-admin`.
It builds a version N-1 generation, and searches run on Postgres until its
backfill finishes. The older release starts while version N is active: it
logs a warning, and its searches through OpenSearch and its indexing fail
until the replacement is recorded.

**New query features wait for `promote`.** While N-1 is active, a search
that needs a field only version N has has no index that can answer it, and no
Postgres fallback. The release that adds version N must not expose such a
feature until N is active; ship it behind a setting turned on after
`promote`, or in a later release.

**Relays from before the release.** Only this runbook enforces "deploy
everywhere first". A relay still on the release before version N skips the
`building` generation while it holds the indexer lease, so that
generation's rows stay queued until an upgraded relay takes the lease.
Its warning names `buzz-admin search-index replace --active <B>` for the
`building` generation; that command would refuse. Upgrade the relay, or run
`abort --generation <B>`.
After `promote`, such a relay fails its searches through OpenSearch and, if
it holds the indexer lease, stops indexing and reports the index
unavailable; rows stay queued, so no write is lost once it is upgraded.
Each of its failed searches reads `search_index_generations` again: the
5-second cache holds only a generation the relay can search.
Such a relay still starts after `promote`, with a warning in its log, so
restarts and scaling keep working.

### What needs a new mapping version

| Change | How |
| --- | --- |
| `refresh_interval`, `number_of_replicas` | In place, on the live index, with `PUT /<index>/_settings`, and set `BUZZ_OPENSEARCH_INDEX_REFRESH_INTERVAL` or `BUZZ_OPENSEARCH_INDEX_REPLICAS` to match so the next generation gets it. No release. The variable takes only a positive interval, so turning refresh off (`-1`) is a live-index change only, undone after the load. See [Index settings](#index-settings). |
| Analyzers, field types, field renames, `_source`, anything else that changes how a stored document looks | A new mapping version and the [blue/green rebuild](#bluegreen-rebuild-zero-downtime), as above. |
| Shard count, fixed when an index is created | Set `BUZZ_OPENSEARCH_INDEX_SHARDS` on every relay, then build a new generation through the blue/green rebuild, at the same mapping version unless the release also brings a new one. |
| A new field | A new mapping version, for now. |

Why a new field is not added to a live index:

- The mapping is `dynamic: strict` and the index name carries its mapping
  version, so every document in a version N index has shape N.
- Nothing in the relay stops it, which is why this rule exists. The relay
  never reads a live index's mapping, only the version recorded for its
  generation, so a field added with `PUT /<index>/_mapping` neither makes it
  report the index unavailable nor builds a new generation.
- Order matters. With `dynamic: strict`, a relay that writes the field before
  every writable index (`active` and `building`) has it gets those writes
  rejected, and their rows parked.
- A rolling deploy leaves gaps. While a relay on the previous release holds
  the indexer lease, it writes documents without the field, and nothing fills
  them in later.
- Existing documents still need a full pass. A field that search filters or
  ranks on must be filled for every stored message, which is the same
  Postgres read a rebuild into a new generation already does.
- Updating documents in place (`_update_by_query`) rebuilds each one from
  `_source`. On an index whose mapping leaves message text out of
  `_source`, that would drop the text from the index. It is possible only
  where the mapping keeps the text.

Revisit this for a field whose feature tolerates older messages lacking it,
once there is a way to add the field to every writable index and deploy
every relay before any relay writes it.

## Known gaps

- **Postgres crash or failover.** The version sequence can hand out values
  again after a Postgres crash or the promotion of an asynchronous replica.
  Rows then stay queued until the sequence passes the versions the index
  holds. If a bulk request sent before the crash also lands after a newer
  write of the same message, the index keeps that message's older text
  until it changes again.
- **Writes applied late.** OpenSearch forgets a delete's version after 60
  seconds (`gc_deletes`), so an older write that lands later, such as a
  previous lease holder's bulk request, brings the deleted document back.
  For a deleted community, the deletion drain's late re-sweep removes such
  documents if they land within 15 minutes of the deletion finishing (see
  [Community deletion](#community-deletion)).
- **Lease drop during index replacement.** A new generation has new names,
  so nothing meant for the old index can land in it. But a bulk batch the
  previous lease holder had in flight when the index was replaced can still
  be acknowledged by the old index and its rows cleared, so a change it
  carried after the new generation's backfill read that message reaches only
  the old index, until the message changes again.
- **Removed text on disk.** A removed document can no longer be found, but
  its words, and its stored text where the mapping keeps it, stay in the
  index's files until OpenSearch merges them. The relay does not force that
  merge.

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
index whose name matches `buzz-messages-v*`, such as one whose generation
is no longer recorded. It deletes from such an index through an alias
of its own, `<index>-purge`, which it attaches first. It lists indexes with
`GET _cat/indices`; if the cluster cannot list them, the step fails and
retries. A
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

OpenSearch upgrades the `buzz-opensearch-data` volume in place, but not back:
after switching to a branch that pins an older OpenSearch image, it refuses to
start until you reset that volume. Remove only the OpenSearch container and its
data, leaving Postgres and the other services alone:

```sh
docker compose --profile search rm -sf opensearch
docker volume rm buzz-opensearch-data
```

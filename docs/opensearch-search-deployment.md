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
| `BUZZ_SEARCH_INDEXER_WORKERS` | Indexer workers on the relay that holds the lease: 1 to 32, default 1. Each holds one connection from `BUZZ_DB_POOL_SIZE`, in an open transaction, for the length of a bulk request, so the relay refuses to start with more workers than half the pool. |
| `BUZZ_OPENSEARCH_PREVIEW` | Required with the URL while OpenSearch indexing is in preview (see known gaps below for late writes and Postgres failover). |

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
3. Set `BUZZ_OPENSEARCH_URL` and `BUZZ_OPENSEARCH_PREVIEW=true` on every
   relay in one deploy. A relay queues only its own writes, so one without
   the settings leaves the index without the messages it stores and with the
   ones it deletes. A relay with them refuses to start before the migrations
   have run. The backfill starts with the first relay to hold the lease.

If a relay without the settings ran after the backfill started, wait until
every relay has them, then delete the index while searches run on
Postgres. The relay clears the backfill progress, creates the index again,
waits 30 seconds before its first write, and backfills every community. It
does the same whenever the index goes missing. Running
`DELETE FROM search_backfill` without deleting the index is
not enough: the backfill reads only live messages, so it would leave the
documents of messages deleted in the meantime. Deleting one community's row
backfills that community again.

To pause indexing, unset `BUZZ_OPENSEARCH_URL` and restart the relays. Queued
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

## What to watch

| Metric | Act when |
| --- | --- |
| `buzz_search_index_lag_seconds` | It keeps growing: the indexer is failing or too slow. Measures active (`parked_at IS NULL`) rows only. After an outage it stays up for up to a minute. |
| `buzz_search_outbox_depth` | It keeps growing, as with the lag. Active (`parked_at IS NULL`) rows counted up to 100,000. |
| `buzz_search_outbox_parked` | Above `0` for a community: OpenSearch refused those documents for good and the indexer parked their outbox rows. |
| `buzz_search_index_rejected_total` | It rises steadily: the cluster refuses those documents for good (including rate-limited retries of parked rows). |
| `buzz_search_index_version_conflicts_total` | It is not zero: the version sequence handed out values again (below). |
| `buzz_search_backfill_remaining_communities` | It is the number of communities with stored messages not yet queued; `0` means every stored message is queued, not yet indexed. Move searches to OpenSearch once it is `0`, active `search_outbox` rows (`parked_at IS NULL`) have emptied, and `buzz_search_outbox_parked` is `0` (or any parked rows are understood). Only the relay that holds the indexer lease sets it, once a pass; a relay that lost the lease stops reporting it after `BUZZ_USAGE_METRICS_IDLE_TIMEOUT_SECS`, so until then two relays may report it: read the largest (`max`). A missing series is not `0`. |
| `buzz_search_shadow_overlap_ratio` | In shadow mode: the share of the top 10 hits both backends returned. |
| `buzz_search_requests_total{backend="opensearch", outcome="error"}` | It rises: at `2` each one is a failed search. `outcome="timeout"` counts the searches that ran out of time apart. |
| `buzz_search_opensearch_skipped_total` | Searches at `1` or `2` that ran on Postgres anyway, by `reason`. `unindexed_kinds` is a search naming a kind the index does not hold (people search) or no kinds, and `unsupported_syntax` a full-text search with a `"phrase"`, a `-word` exclusion or `or`, which the index does not parse yet. `shadow_busy` rising means shadows are being dropped because 32 are already in flight. |
| `buzz_search_backend_flag_invalid_total` | It is not zero: `buzz.relay.search.backend` holds a value other than `0`, `1` or `2`, which means `0`. |

None of these metrics has a community label except `buzz_search_outbox_parked`,
which has a series only for a community with parked rows (one whose rows
cleared reads `0` until the exporter drops it as idle): acting on a parked row
needs its community, and few communities have any. Logs name the community
of each rejection, version conflict, and completed backfill. To see which
communities are still backfilling and how far each has got:

```sh
psql -c "SELECT c.id, b.cursor_created_at, b.enqueued FROM communities c LEFT JOIN search_backfill b ON b.community_id = c.id WHERE c.deletion_state = 'active' AND c.deleted_at IS NULL AND b.completed_at IS NULL"
```

A community with no `search_backfill` row has not started.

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
| `1` (shadow) | Postgres | runs the same first-page query alongside; only compared and measured |
| `2` | OpenSearch | a failed search fails the request; nothing falls back to Postgres |

Move a relay `0` → `1` → `2`, and back to `0` to roll back. With LaunchDarkly
(the `relay` context) a change applies within seconds. The `environment`
provider is read at startup, so a change there takes a restart:

```sh
BUZZ_FEATURE_FLAGS_PROVIDER=environment BUZZ_FEATURE_FLAG_BUZZ_RELAY_SEARCH_BACKEND=1 just relay
```

Searches that name a kind other than a message kind (people search) or no
kinds stay on Postgres at every value (`unindexed_kinds`), as do full-text
searches with a `"quoted phrase"`, a `-word` to exclude or `or` between
words (`unsupported_syntax`), which OpenSearch does not read yet.

The backends differ on edited messages: Postgres matches the text a message
was stored with, and the index holds its latest edit. OpenSearch
also matches words one or two typos away, and a query of three or more
words needs only three quarters of them, when sorted by relevance. So
shadow overlap drops for searches that touch edited messages, misspell a
word or name more words than a message holds, and moving to `2` changes
their results. Prefix searches overlap less too: OpenSearch
completes a last word from 2 characters where Postgres needs 3 (a shorter
one finds nothing there), and the two rank prefix matches differently.

A new message is searchable on OpenSearch only after the index refreshes:
every 30 seconds on a self-hosted cluster, on its own schedule on
Serverless. Postgres finds it as soon as it is stored.

## Changing the mapping

The index name carries its mapping version (`buzz-messages-v3`), and a relay
never writes into an index of another version: if the alias `buzz-messages`
points elsewhere, every indexing pass fails, searches through OpenSearch
fail, and the outbox grows. To move to a new version:

1. Set `buzz.relay.search.backend` to `0`.
2. Upgrade every relay. A relay still on the old version that holds the
   indexer lease would recreate the old index behind the alias, and every
   upgraded relay would then fail its indexing passes.
3. Delete the old index once the rollout is steady — do not delete it during
   a deploy or relay restart, so an in-flight lease handoff cannot race with
   rebuilding the index. The relay creates the new index, clears the backfill
   progress and backfills every community again.
4. Wait until `buzz_search_backfill_remaining_communities` is `0`, active
   `search_outbox` rows (`parked_at IS NULL`) have emptied, and
   `buzz_search_outbox_parked` is `0` (or any parked rows are understood),
   then move to `1` and later `2`.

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
- **Lease drop during index deletion.** The indexer re-checks its lease
  between steps and batches, but a single bulk batch already in flight when
  the lease drops during an index deletion could still land on a newly
  recreated OpenSearch Serverless index during its settle window.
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
warning, records the error on the deletion request, and retries. Each bulk
delete that removes documents counts as progress, so a large community whose
purge keeps timing out part-way is retried rather than blocked after eight
attempts.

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
`BUZZ_OPENSEARCH_URL=http://localhost:9200` and `BUZZ_OPENSEARCH_PREVIEW=true`):

```sh
just search=1 relay           # or `just search=1 dev` with the desktop app
```

Or uncomment `BUZZ_OPENSEARCH_URL=http://localhost:9200` and
`BUZZ_OPENSEARCH_PREVIEW=true` in `.env` — `just relay` and `just dev` will
then start `buzz-opensearch` automatically.

Inspect the index or run the full Postgres + OpenSearch search test suite:

```sh
curl -s 'localhost:9200/buzz-messages/_search?pretty'
just test-search              # runs Postgres FTS + OpenSearch tests
just test-search -E 'binary(postgres_opensearch_search)'
```

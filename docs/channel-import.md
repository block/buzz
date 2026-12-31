# Historical Channel Import Protocol (`/buzz/v1/imports`)

This document specifies Buzz's opt-in, source-agnostic HTTP session protocol for
importing historical chat archives into existing `stream` channels without
routing backdated traffic through live WebSocket ingest or triggering push
notifications and mention storms.

## Why an HTTP Accessory Surface?

Buzz is Nostr-first (`AGENTS.md`): channel creation (`kind:9007`), live
messages (`kind:9`), and historical reads (`REQ`) all use Nostr. Historical
bulk ingestion is an explicit, opt-in HTTP exception because normal `/events`
ingest deliberately enforces:

- timestamp freshness (`created_at` within ±900 s),
- live WebSocket fan-out to connected subscribers,
- push notification wakes and mention indexing, and
- single-event transactions rather than resumable, sequence-checked batches.

All imported messages are stored as standard relay-signed NIP-29 `kind:9`
events with NIP-10 thread tags, `["buzz:import-source", ...]` provenance, and
original historical `created_at` timestamps older than the 30-day unread
retention horizon (plus a 15-minute clock-skew margin, with `received_at`
capped at `LEAST(created_at, clock_timestamp())`). Imported messages do not
earn attention (see `docs/buzz-v1-activity.md`), so activity repair never
selects them as channel or thread previews and mobile unread catch-up never
counts them toward unread totals or its per-channel page limit. Every client
reads and searches imported history through ordinary Nostr `REQ` filters and
full-text search.

## Enabling & Configuration

Channel import is **disabled by default** (`404 Not Found` on all routes).

| Env var | Default | Purpose |
|---|---|---|
| `BUZZ_CHANNEL_IMPORT_ENABLED` | `false` | Enables `/buzz/v1/imports/*` routes and NIP-11 `buzz-v1-channel-import` discovery (requires `BUZZ_V1_ENABLED=true`). |

Operator overrides and verified `author.trusted_actor_pubkey` attribution reuse
the relay's existing Operator role (`RELAY_OPERATOR_PUBKEYS`, owner fallback,
or `relay_operators` DB grants resolved via `api/admin/auth.rs`) and emit
tamper-evident `AuditAction::ChannelImport` audit log entries.

## Rolling Deployment & Rollback

Because historical imports write backdated `created_at` timestamps older than
`CREATED_AT_FLOOR_SECS`, **every relay pod and deletion executor in the
deployment must enforce the new replica-fence probe pin table before the first
import session runs**:

1. **Phase 1 — Schema and reader rollout (`BUZZ_CHANNEL_IMPORT_ENABLED=false`):**
   Apply the `channel_import_jobs` migration and roll out the updated `buzz-relay` and deletion-executor binaries across all
   pods with `BUZZ_CHANNEL_IMPORT_ENABLED=false`. Old relay pods do not collect
   channel-import pins in `ReplicaFence`, so mixed versions must never accept
   backdated writes.
2. **Phase 2 — Enable writers:** Only after 100% of pods are running the new
   version, set `BUZZ_CHANNEL_IMPORT_ENABLED=true` where needed.
3. **Rollback:** Set `BUZZ_CHANNEL_IMPORT_ENABLED=false` on all pods first, then
   wait until all active sessions finish (or idle-expire after 300 s) plus
   `IMPORT_PIN_RETENTION_SECS` (1800 s) before rolling back relay binaries.
   **Privacy constraint:** any rollback target binary must retain the
   `private -> open` visibility guard in `update_channel_on` (refusing
   visibility changes for channels with `require_private_target = true` jobs),
   or operators must verify that no `require_private_target = true` channels
   exist in `channel_import_jobs` before downgrading past it.

## Endpoints & Session Lifecycle

All job-level endpoints are channel-scoped (`/channels/{channel_id}/jobs/...`)
to align with Buzz's channel-sharded storage model (`Scope::Channel`).

1. **Create or select a target channel via Nostr.** New channels are created
   normally via signed NIP-29 `kind:9007` (for example `buzz channels create`).
   Imports target an existing, active, unarchived, non-TTL `stream` channel UUID.
2. **Start or resume a session:** `POST /buzz/v1/imports/jobs` (16 KiB body limit)
   - Requires NIP-98 / NIP-FI authentication, active moderation standing (not
     banned or timed out), and target-channel `owner`/`admin` role (or a relay
     Operator).
   - Enforces at most one active session per channel (reaping idle-expired
     abandoned sessions automatically) and at most 4 concurrently open sessions
     per community (`409 Conflict` when exceeded).
   - When `require_private_target: true` is set, the server requires the target
     channel to be `private` on start, resume, and every batch commit, and
     permanently refuses subsequent `private -> open` visibility updates on
     that channel (`update_channel_on`), even after completion or abort. Note
     that the relay does not inspect the external source archive itself:
     clients are responsible for setting `require_private_target: true` for
     private sources.
   - Arms a 75-second post-commit replica warm-up barrier (`warm_until`) and
     returns `202 Accepted` immediately with `retry_after_secs`,
     `last_batch_seq`, and batch limits (`max_batch_messages = 100`,
     `max_batch_bytes = 2 MiB`).
3. **Inspect sessions:**
   - `GET /buzz/v1/imports/channels/{channel_id}/jobs` — lists recent sessions
     for `channel_id` visible to the caller (or relay Operator).
   - `GET /buzz/v1/imports/channels/{channel_id}/jobs/{id}` — returns one
     session's status and cursor (`404 Not Found` if missing or unreadable).
4. **Stream sequential batches:** `POST /buzz/v1/imports/channels/{channel_id}/jobs/{id}/batches` (2 MiB body limit)
   - Enforces a per-pod concurrency semaphore (`429 Too Many Requests` with
     `Retry-After` when busy), runs authorization, session-state, and
     idempotent duplicate-ack preflight before any media I/O or signing, and then
     checks the search outbox backfill queue bound using the live effective
     worker count (`BUZZ_SEARCH_INDEXER_WORKERS` capped by
     `buzz.relay.search.indexer-workers`, or the conservative 1-worker bound
     before flags initialize), returning `429 Too Many Requests` with
     `Retry-After` and `code: "search_outbox_busy"` when at or above the bound
     so imports cannot queue an archive ahead of fresh posts while search
     indexing is paused. This check is a preflight threshold rather than a
     queue reservation, so batches already admitted concurrently across pods
     can briefly overshoot the bound.
   - Requires every imported message `created_at` to be older than
     `IMPORT_MIN_AGE_SECS` (30 days + 15-minute clock-skew margin); recent or
     future timestamps are rejected with `400 Bad Request` (`invalid_timestamp`).
   - Before `warm_until` elapses, returns `425 Too Early` with `Retry-After`.
   - Each batch carries a 1-based monotonic `seq` and up to 100 canonical
     `ImportMessage` items (`buzz-import` crate).
   - Relay-signs deterministic `kind:9` events off the DB lock (in
     `spawn_blocking`), commits with set-based `UNNEST` writes, updates
     historical `thread_metadata.last_reply_at`, enqueues `search_outbox`, and
     advances `last_batch_seq` atomically.
   - Skips every message whose source ID is already in the channel (see
     [Re-importing](#re-importing)).
   - Retrying `seq == last_batch_seq` with the identical payload returns
     `200 OK` with `duplicate: true` without duplicating rows or re-checking
     media storage.
   - Status codes: `400 Bad Request` (invalid request, a source ID repeated
     within the batch, or `invalid_timestamp` for recent/future messages),
     `409 Conflict` (sequence conflict, deleted reply parent, or closed session), `410 Gone` (idle expiry past 5 minutes —
     call `POST /jobs` with `resume_job_id` to re-arm warm-up),
     `413 Payload Too Large` (body limit exceeded), `425 Too Early` (warming
     up), `429 Too Many Requests` (pod batch permits saturated or search outbox
     at/above its backfill queue bound).
5. **Complete or abort:** `POST /buzz/v1/imports/channels/{channel_id}/jobs/{id}/complete`
   or `POST /buzz/v1/imports/channels/{channel_id}/jobs/{id}/abort` (1 KiB body limit)
   - Idempotent when already in the target terminal state; returns `409 Conflict`
     when attempting to transition between different terminal states.
   - `abort` allows the original requester, any current channel `owner`/`admin`,
     or a relay Operator to clean up an open session even if the channel was
     archived, deleted, or converted to a TTL channel.

## Re-importing

An imported message is identified by its source namespace, source channel and
source message ID, which its `buzz:import-source`, `buzz:import-channel` and
`buzz:import-id` tags carry. No separate mapping table exists: each batch finds
earlier messages by `buzz:import-id` through the GIN index on `events.tags`, so
a later session sees everything an earlier one imported into the channel. The
search runs once per attempt, after the queue bound check and before the commit
takes any lock. The commit does not repeat it: a channel has one open session at
a time, so the session and sequence checks made under the lock prove that nothing
was imported in between.

- **The first version is kept.** A message that is already in the channel is
  skipped, even when its content changed at the source. Importing again does not
  update it.
- **Deleted messages stay deleted.** A message that was imported and then deleted
  in Buzz is skipped too.
- **Erased messages stay erased.** [Account cleanup](operator-user-deletion-executor.md#content-batches)
  of someone an operator mapped imported messages to keeps an empty tombstone with
  the source channel and message ID, so importing again skips those messages too.
- **Source IDs must be opaque.** Because they [outlive account cleanup](operator-user-account-retention.md),
  source message and channel IDs must not contain names, email addresses or other
  personal data. The relay does not check this.
- **Skipped messages need no media access.** Their attachment URLs must still be
  valid, but only the attachments of new messages are authorized against the
  importer.
- **Replies find earlier parents.** A new reply attaches to a parent that an
  earlier batch or an earlier session imported. If that parent was deleted, the
  reply is imported as a top-level message.
- **A source ID repeated within one batch is an error** (`400 Bad Request`). Reused
  in a later batch, it is skipped.

## Trust Boundaries & Replica Safety

- **Attribution:** Non-operator channel owners and admins cannot mint
  relay-signed `["actor", pubkey]` tags (`author.trusted_actor_pubkey` is
  rejected with `403 Forbidden` unless the caller holds the relay Operator
  role). Note that non-operator admins still supply free-text `display_name`
  strings rendered as `**Display Name**: …` inside relay-signed backdated
  events; clients and auditors can distinguish imported messages by their
  `buzz:import-source`, `buzz:import-channel`, `buzz:import-id`, and
  `buzz:import-author` provenance tags. By default, `buzz import slack` renders
  text-prefix attribution unless an operator supplies an explicit user mapping.
- **Attachments:** When `attachments[].url` is set, the relay requires a
  canonical local Blossom URL under the tenant's media base
  (`media_base_url_for_tenant`), verifies `sha256` parity, authorizes every
  blob the batch can publish against the authenticated importer via
  `media_storage.get_sidecar` + `db.media_access` under `BUZZ_MEDIA_READ_MODE`,
  emits NIP-94 `imeta` tags, and records `media_publications` transactionally
  with the batch. Attachments of messages the batch skips are validated but cause
  no storage or access lookup. Plain links in message prose are not treated as Blossom
  attachment claims.
- **Replica freshness fence:** Each pod's writer probe collects active and
  recently-ended `channel_import_jobs` pins on the writer clock and publishes
  them into `ReplicaFence` in memory — adding **zero extra SQL queries** to
  covered replica reads and avoiding any global proof-age cap on non-importing
  channels. Covered reads for an importing channel route to the writer during
  the import and unpin automatically once the reader proves a writer heartbeat
  committed strictly after the session ended. Imports reject TTL-enabled
  channels to preserve a single lock order with live message persistence.

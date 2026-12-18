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
events with NIP-10 thread tags and original historical `created_at` timestamps,
so every client reads and searches imported history through ordinary Nostr
`REQ` filters and full-text search.

## Enabling & Configuration

Channel import is **disabled by default** (`404 Not Found` on all routes).

| Env var | Default | Purpose |
|---|---|---|
| `BUZZ_CHANNEL_IMPORT_ENABLED` | `false` | Enables `/buzz/v1/imports/*` routes and NIP-11 `buzz-v1-channel-import` discovery (requires `BUZZ_V1_ENABLED=true`). |
| `BUZZ_CHANNEL_IMPORT_OPERATOR_PUBKEYS` | empty | Optional comma-separated 64-char hex pubkeys authorized to push imports across channels without holding per-channel `owner`/`admin` roles and permitted to supply verified `author.trusted_actor_pubkey` bindings. |

## Rolling Deployment & Rollback

Because historical imports write backdated `created_at` timestamps older than
`CREATED_AT_FLOOR_SECS`, **every relay pod and deletion executor in the
deployment must enforce the new replica-fence rules before the first import
session runs**:

1. **Phase 1 — Schema and reader rollout (`BUZZ_CHANNEL_IMPORT_ENABLED=false`):**
   Apply the `channel_import_jobs` / `channel_import_event_map` migration and
   roll out the updated `buzz-relay` and deletion-executor binaries across all
   pods with `BUZZ_CHANNEL_IMPORT_ENABLED=false`. Old relay pods do not inspect
   `channel_import_jobs` or enforce `MAX_ACCEPTED_PROOF_AGE` (60 s), so mixed
   versions must never accept backdated writes.
2. **Phase 2 — Enable writers:** Only after 100% of pods are running the new
   version, set `BUZZ_CHANNEL_IMPORT_ENABLED=true` where needed.
3. **Rollback:** Set `BUZZ_CHANNEL_IMPORT_ENABLED=false` on all pods first, then
   wait at least `IMPORT_SESSION_IDLE_SECS + IMPORT_PIN_EXPIRY_GRACE_SECS`
   (375 s) — or until all active sessions finish plus
   `IMPORT_POST_COMMIT_PIN_SECS` (75 s) — before rolling back relay binaries.

## Session Lifecycle

1. **Create or select a target channel via Nostr.** New channels are created
   normally via signed NIP-29 `kind:9007` (for example `buzz channels create`).
   Imports target an existing, active, unarchived `stream` channel UUID.
2. **Start or resume a session:** `POST /buzz/v1/imports/jobs`
   - Requires NIP-98 / NIP-FI authentication, active moderation standing (not
     banned or timed out), and target-channel `owner`/`admin` role (or an
     allowlisted operator pubkey).
   - Enforces at most one active session per channel (reaping idle-expired
     abandoned sessions automatically).
   - Arms a 75-second replica warm-up barrier (`warm_until`) and returns
     `202 Accepted` immediately with `retry_after_secs`, `last_batch_seq`, and
     batch limits (`max_batch_messages = 500`, `max_batch_bytes = 2 MiB`).
3. **Stream sequential batches:** `POST /buzz/v1/imports/jobs/{id}/batches`
   - Before `warm_until` elapses, returns `425 Too Early` with `Retry-After`.
   - Each batch carries a 1-based monotonic `seq` and up to 500 canonical
     `ImportMessage` items (`buzz-import` crate).
   - Re-checks NIP-98/NIP-FI auth, serialized NIP-FI disconnect/grant locks,
     moderation timeouts, active `stream` channel state, and `owner`/`admin`
     role inside the batch write transaction.
   - Resolves `parent_source_message_id` across batches using
     `channel_import_event_map`, relay-signs deterministic `kind:9` events,
     updates historical `thread_metadata.last_reply_at`, enqueues
     `search_outbox`, advances `last_batch_seq`, and commits atomically.
   - Retrying `seq == last_batch_seq` with the identical payload returns
     `200 OK` with `duplicate: true` without duplicating rows.
   - If a session sits idle past `session_expires_at` (5 minutes), batch
     commits return `410 Gone`; call `POST /buzz/v1/imports/jobs` with
     `resume_job_id` to re-arm the 75-second warm-up and continue from
     `last_batch_seq + 1`.
4. **Complete or abort:** `POST /buzz/v1/imports/jobs/{id}/complete` or
   `POST /buzz/v1/imports/jobs/{id}/abort`
   - Transitions the session to a terminal state while holding a 75-second
     post-commit writer pin (`writer_pinned_until`) so read replicas finish
     replaying the final committed rows before resuming covered reads.

## Trust Boundaries & Replica Safety

- **Attribution:** Ordinary channel owners and admins cannot forge another
  member's Buzz authorship. `author.trusted_actor_pubkey` (which produces a
  relay-signed `["actor", pubkey]` tag) is rejected with `403 Forbidden` unless
  the caller's pubkey is explicitly listed in
  `BUZZ_CHANNEL_IMPORT_OPERATOR_PUBKEYS`. Otherwise messages render with bold
  preserved display names and explicit `buzz:import-*` provenance tags.
- **Attachments:** When `attachments[].url` is set, the relay requires a
  canonical local Blossom URL under the tenant's media base
  (`media_base_url_for_tenant`), verifies `sha256` parity, authorizes every
  referenced blob against the authenticated importer via
  `media_storage.get_sidecar` + `db.media_access` under `BUZZ_MEDIA_READ_MODE`,
  emits NIP-94 `imeta` tags, and records `media_publications` transactionally
  with the batch. Missing files may be represented as neutral metadata stubs or
  omitted by the importer.
- **Replica freshness fence:** `ReplicaFence::resolve()` rejects proofs older
  than `MAX_ACCEPTED_PROOF_AGE` (60 s), strictly shorter than the post-commit
  75-second session warm-up, 75-second expiry grace window, and 75-second
  post-commit pin window. Covered replica reads inspect `channel_import_jobs`
  on their `REPEATABLE READ` snapshot and fail closed to the writer while a
  session is live, within its expiry grace window, or within
  `writer_pinned_until`. Imports reject TTL-enabled channels to preserve a
  single lock order with live message persistence.

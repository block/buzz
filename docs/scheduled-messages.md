# Scheduled messages

The relay owns a durable, private queue of exact user-signed kind 9 messages.
Delivery runs with all clients closed. Desktop, web and mobile prepare ordinary
messages, mentions, attachments and thread tags before signing with the selected
future timestamp. The queue stores signed events.
The scheduled timestamp is the event's timestamp. After an outage a late delivery
appears at its originally selected time in event history.

## Using scheduled messages

Scheduling is available when the community relay advertises support. On desktop,
install and enable the optional Scheduled messages plugin; on web, enable it in
the plugin catalog. Then open the menu beside Send. On mobile, open the
composer's calendar menu and choose **Schedule message**. Select a future local
date and time, check the timezone, and wait for confirmation. Uploads finish
before the message is scheduled.

Open **View scheduled messages** from the desktop or web Send menu, or the
plugin's **Scheduled** page. Disabling the plugin keeps accepted schedules on
the relay. On mobile,
open **Activity → Scheduled** or use the composer menu.

- **Edit** and save changes to keep the selected delivery time. If that time has
  passed, choose a new future time before saving.
- **Change time** reschedules the same message while preserving its content.
- **Move to drafts** asks for confirmation and waits for the relay to confirm
  cancellation before making the local draft sendable. Existing destination
  drafts stay intact; the cancelled message remains available for recovery.
- A failed or unconfirmed change stays visible with a retry or recovery action.
  Recent delivered messages appear as **Sent**.

The relay delivers confirmed scheduled messages even when every app is closed.
If it is unavailable at the selected time, it retries after recovery. Access
revocation or an invalid destination can leave a message failed for review.
Moving to drafts cancels the shared schedule, but the recovered draft is local
to the device that initiated the move.

## Enable and roll back

Set `BUZZ_SCHEDULED_MESSAGES=on` to advertise
`buzz-scheduled-messages-v1`, serve the endpoint and start the worker.
With scheduling off, the endpoint returns 404.
Scheduling requires a writer pool size of at least two connections
(`BUZZ_DB_POOL_SIZE`). A held claim uses one connection while ordinary
ingest authorization reads use another.

1. Deploy the separate deletion compatibility release to **every relay, deletion
   executor and operator CLI** before applying the expansion. That release lists
   `scheduled_messages` in `PENDING_SCOPED_TABLES` and is the minimum rollback
   version after expansion. Current deletion executors skip unlisted expansion
   tables, but rollback binaries must purge queue rows after newer writers have
   created them.
   Build that release from current main so it also recognizes all tenant tables
   already deployed, including the search tables; an older compatibility branch
   snapshot is not a supported rollback binary.
2. Apply migrations 0112 and 0113 or their matching desired-state table and indexes.
   Migration 0113 verifies an existing exact expiry index before accepting it.
   For an out-of-band build that needs to keep writers active, prebuild
   the declared `scheduled_messages_expiry` index with
   `CREATE INDEX CONCURRENTLY`, then apply 0113.
3. Replace **every relay process sharing this writer**, with the feature still
   off, so every replica-fence probe understands pending queue reservations.
   Confirm that no older probe process remains, including workers and canaries.
4. Upgrade every user deletion executor and every operator CLI that can perform
   user deletion to the scheduling-aware version. The compatibility release
   covers community purge. User content cleanup needs the scheduling-aware
   queue selector and final verification.
5. Enable the flag, then deploy clients that recognize the advertised extension.
   Verify delivery with clients closed, queue access isolation and replica reads.

To pause delivery, turn the flag off on every worker. In-flight delivery can
finish during shutdown. The relay rechecks retained work and delivers it late
when scheduling resumes. Keep reservation-aware probes deployed while pending
rows exist. To downgrade to an older version, close replica routing and
explicitly resolve all queued work first.

Keep the expanded schema during rollback. After 0112 and 0113 have applied,
disable startup auto-migration (`BUZZ_AUTO_MIGRATE=off`) for older binaries.
The older SQLx migrator otherwise refuses the unrecognized versions at startup.
Keep scheduling-aware user deletion executors and operator tools while the
expanded schema contains queue records.

## Protocol

`POST /scheduled-messages` uses ordinary member HTTP admission with NIP-98
bound to the exact URL, method and body. Admission applies replay protection,
community resolution, NIP-FI policy, rate limits and current relay membership.
The proved identity owns the queue for the request's host. The body is limited
to 40 KiB, signed events to 32 KiB and content to 24 KiB. Only kind 9, one
UUID `h` destination and
future timestamps within 120 days are accepted. The sender must currently hold a
non-guest conversation membership. On membership-required relays, scheduling
new or revised messages also requires direct relay membership. Delegated
members can list and cancel existing items. Dispatch rechecks current access
and holds membership through the event commit.

| Action | Body fields besides `action` |
| --- | --- |
| `list` | None |
| `create` | `id` (UUID idempotency key), `event` |
| `update` | `id`, `revision` (integer), `event` |
| `cancel` | `id`, `revision` |
| `send_now` | `id`, `revision`, freshly signed `event` |

The relay checks exact create, update and send-now retries by owner, queue ID,
revision and signed event before checking the timestamp. Send-now uses the
signed timestamp for its queue time. Retry with the same signed event.

Mutations return `{"accepted":true}` after commit. Listing returns `messages`
with `id`, `revision`, `event`, `send_at`, `status`, `error`, plus
`sent_history_limit:100`. Each owner can have up to 256 scheduled or failed rows
and up to 4,096 total rows per community. The list includes up to 100 recent
sent rows. Cancellation removes the stored message body and retains a receipt
so an exact retry can recover its acknowledgement after the row leaves the list.
The relay keeps cancellation receipts and sent rows for at least 120 days after
the later of the selected send time and the delivery or cancellation. Community
and user deletion can remove them sooner. After the window, a missing row leaves
the operation unresolved unless the client can confirm its outcome independently.

Conflicting revisions or rebinding an event already attached to another queue
ID return 409.
Send-now preserves the reviewed content and tags and replaces only its timestamp
and signature. Refresh the list before changing another revision. A response loss
leaves acceptance uncertain. Retry the same create ID and signed event.

This HTTP resource holds private relay execution state. Only the owner can read
their queue, and the delivered artifact is an ordinary signed Nostr event.

## Atomic delivery and recovery

Each sweep scans at most 100 due candidates, with a randomized startup phase and
a one-second wait between healthy sweeps. A worker admits one community
transaction and claims one row with
`FOR UPDATE SKIP LOCKED`. Edits, cancellation and sending serialize on that row.
The shared ingest path performs ordinary signature, channel, ban, threading,
media and authorization checks. Event insertion, mentions, thread metadata,
durable search work, DM visibility updates and sent status commit on the held
claim transaction. Push enqueue follows the normal post-commit path. Losing the
claim connection rolls back its writes. Stable event IDs deduplicate crash
recovery, and an already stored event counts as sent even if it was later deleted.

Transient storage or access failures retain work with exponential backoff. After
12 unsuccessful attempts the row becomes failed and can be edited or cancelled. If a
failed insert has rolled back its claim, recording backoff reacquires only the
same pending revision; cancellation, edits and successful delivery are preserved.
Permanent refusals stay visible as failed; users may edit/reschedule or cancel.
Fan-out and other external effects use the ordinary ingest recovery behavior
after commit.

## Replica completeness

Ordinary channel writes enforce an insert-time timestamp floor of 960 seconds.
A previously queued event may be older after downtime. Its held scheduled claim
authorizes the original timestamp for that exact signed event.

Every reservation-aware writer probe caps its ordinary proof wall at
`min(send_at)-301` across pending rows, before committing the heartbeat token.
The event timestamp is at least `send_at-300`, so it is strictly above every
proof issued before the event's commit. The reservation disappears in that
commit, which precedes the next heartbeat that advances past the event.
Cancellation removes the reservation.

Admission uses the **database clock after lock waits**: a new/revised reservation
must have `send_at >= DBnow-300`, and `created_at >= send_at-300`. Thus its earliest
possible timestamp, `DBnow-600`, stays newer than an already proved ordinary wall
(`S-965`). Transactions open during a probe are additionally bounded by its
oldest-open-transaction term. This preserves previously retained proofs even
when a reservation is created after their heartbeat. An overdue pending item may
hold the replica wall back until resolved. Reads beyond that wall use the writer.

The proof depends on every probe using reservations. Follow the rollout and
rollback sequence above whenever changing either the version or the flag.

## Local verification

Use an isolated PostgreSQL/Redis relay with the feature enabled. From the modern
app checkout, run `BUZZ_SCHEDULED_TEST_RELAY=http://127.0.0.1:3000 pnpm exec vitest
run src/features/relay/scheduled-messages.live.test.ts`. The test refuses remote
hosts, uses fictional random keys, and exercises authenticated queue operations
through the real app service. The relay's database regressions additionally cover
overdue insertion, replica reservation release, lost claims, stale revisions,
worker exclusion, retry backoff and community deletion.

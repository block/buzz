# Private-channel media revocation

`BUZZ_MEDIA_READ_MODE` is a startup setting: `off` (default), `shadow`, or
`enforce`. Unknown values fail startup. Channel revocation is effective only
in `enforce`. Blossom authentication, tenant binding, and community admission
remain mandatory in every mode.

## Read policy

Every GET and HEAD, including each Range request, authorizes the parent hash
before returning blob bytes, thumbnail bytes, existence, size, or range errors.
A tenant sidecar lookup precedes the new database lookup. Authorization uses
a fresh primary-database repeatable-read snapshot, without membership caches
or replicas. A removal committed before that snapshot excludes the member.
A request authorized before removal may finish afterward.

A file is readable through any current readable reference. Shared bytes may
therefore remain readable through another open channel or a DM the person
still belongs to. Channel owners/admins have no blanket exception to private
channel membership. Ordinary REQ event visibility, recipient-gated kinds and
encrypted engrams retain their restrictions. Gift-wrap ciphertext itself
cannot supply hidden attachment references.

Counted references are imeta `url` and `image` fields, link-preview snapshot image/favicon fields, profile `picture` (or `image` when
`picture` is absent) and `banner` fields, group metadata `picture` tags, and emoji tags on emoji lists
and sets and per-emoji entries (kind 30180). Persona definitions (kind 30175)
count `avatar_url`, with the same owner-only/shared visibility as their events.
Root-relative paths and the tenant's HTTP/HTTPS media bases count.
Animated profile descriptors count their poster and decoded animation URL
independently, with the same tenant check on each. The indexed profile lookup
expects hash characters to remain literal, as in the desktop descriptor.
Republish over-encoded hashes such as `%61` or JSON Unicode-escaped hash characters such as `\u0061` using canonical URLs. Ordinary Unicode escapes in profile names are supported; the URL hash must remain plain ASCII. A pasted URL in free text alone grants nothing; messages must publish imeta.
Deleted events/channels grant nothing. Only the newest live edit supplies a
message's attachments; its original must remain live. Original link-preview
snapshots remain readable through an edit unless the original or any live edit carries the exact
`["link-preview","none"]` marker; later edits do not undo suppression; this does not retain removed attachments.
Superseded profiles
are excluded. Current community icons grant community-wide access.

The read path probes the existing tags GIN index for imeta hashes and exact
local URL aliases. It scans content only for current kind-0 profiles and kind-30175 persona avatar fields in the
community, never all message bodies. LLVM/JIT is disabled only in this short authorization transaction: compiling
partitioned permission probes costs seconds without amortizing that cost.
Other database work retains its configured JIT policy. A two-second statement deadline and a
1,024-candidate budget per probe and a 16 MiB aggregate work budget bound each lookup. An accessible candidate can succeed
before an overflow refusal. Candidates stream one at a time rather than allocating an entire page of message bodies. Budget exhaustion or a database failure returns
503; an inaccessible/missing reference returns 404. NIP-FI strict mode keeps
its existing authorization-unavailable response contract.

## Media reference index: expand and dual-write

`media_references` can store derived reference keys for newly inserted events.
This release does not read it for authorization or backfill existing events.
The additive schema does not build an index on the `events` table.

Follow the [tenant table rollout rules](database.md#checklist-adding-a-tenant-owned-community_id-table):

1. First deploy the release that lists `media_references` as a pending scoped
   table, including to any community deletion executors that can run during a
   rollback. It accepts both schemas and purges the table when present.
2. Apply the schema before or with this release. Roll it out with
   `BUZZ_MEDIA_REFERENCE_WRITER_ENABLED=false` (the default). Cleanup is
   enabled even with the writer off.
3. Once all serving event mutators and community/user deletion executors and
   operator commands are upgraded, and older in-flight work has drained, set
   `BUZZ_MEDIA_REFERENCE_WRITER_ENABLED=true` and restart the relays. Check
   that a new reference is written and that erasure removes it. To stop new
   projection writes, set it back to `false` and restart; cleanup continues.

The pending-table release preserves **community purge** on a binary rollback,
not per-event index maintenance. Do not run older user erasure tools while the
projection contains rows. Older event mutators can leave orphan rows; verify
and reconcile the projection before any future indexed read cutover after a
rollback. An older binary with auto-migration enabled may reject a newer schema;
follow the rollback guidance in [database.md](database.md).

The writer deduplicates by exact `(hash, base)` and uses one SQL statement with
three arrays per event with references; an empty projection issues no SQL.
Each reference needs at least 71 URL bytes (`/media/` and a 64-byte hash). The
default 512 KiB WebSocket message limit (`BUZZ_MAX_FRAME_BYTES`) therefore
bounds an event to at most 7,384 such URLs even before JSON and tag overhead.
The HTTP `/events` body limit is 2 MiB (at most 29,537 at the same minimum).
The profile parser additionally bounds content-derived candidates to four
URLs (poster and animation in each of two profile fields). Foreign bases are
recorded separately; do not truncate them or treat this table as an authority
to grant access. Before rollout, measure write latency and rows per event on
representative staging traffic, including events with many distinct bases.

### Historical repair and read-source rollout

`BUZZ_MEDIA_REFERENCE_SOURCE` is read at startup and defaults to `legacy`.
It only selects the source of candidates; it does not turn on private-media
revocation or bypass membership, recipient, edit, or event visibility checks.
Keep reads on `legacy` while bringing up continuous projection coverage:
deploy the schema, drain old event/erasure executors, then enable the writer
on **every** serving relay before starting the backfill.

1. Start `media.references.v1` with `buzz-admin backfills --origin <admin-origin> start media.references.v1`.
   The definition is manual, including when `BUZZ_AUTOMATIC_BACKFILLS=true`.
   Start and successful validation are blocked on a relay whose local writer
   is off. This check does not attest writer coverage across the fleet.
   Start it off-peak and monitor database row-lock waits, ingest latency, and
   pool saturation. A repair batch can hold `FOR SHARE` on up to 5,000 event
   rows. Empty databases finish through the same start/validation lifecycle.
2. Verify `completed` using `show media.references.v1`. The repair and
   historical sweep walk bounded pages in one tenant at a time. Validation
   persists a separate read-only cursor after each slice and can resume under
   a new claim without restarting or marking partial checks successful. The
   five-minute validation deadline applies to a slice, not the whole fleet.
   Rehearse on representative payloads. The sweep removes reference rows with
   absent or soft-deleted parents through its recorded bound. Validation
   checks expected keys for live events and rejects physically missing parents
   through the projection bound. Normal soft deletion can leave tombstone
   rows after that sweep; indexed reads always require a live parent.
3. Set `shadow_compare` on a staging relay and restart. Legacy stays authoritative.
   At most one comparison per process runs at a time, using spare pool and
   authorization capacity, with no queue. Watch `capacity` refusals during
   the rehearsal. If the legacy lookup errors, times out, or exhausts its
   budget, no comparison is launched; shadow metrics do not show whether
   the index could have decided those requests. Histograms
   `buzz_media_reference_shadow_seconds` and
   `buzz_media_reference_shadow_legacy_seconds` time paired samples, and
   `buzz_media_reference_shadow_mismatches_total` records both decisions.
   The lookups use separate repeatable-read snapshots, so concurrent edits,
   deletes, or membership changes can cause differences. Check mismatches
   against quiescent fixtures before deciding whether to cut over.
4. After validation and a satisfactory shadow run, set `index` and restart.
   Requests fall back to legacy when this relay's writer is off, the backfill
   is incomplete, or the tenant base is noncanonical. Do not configure `index`
   early: a relay can switch on its next lookup after completion. Index
   candidates are point-joined to current events and retain legacy extension
   and profile eligibility. Restart with `legacy` to roll back reads. If the
   writer fleet ever stopped maintaining the projection, **do not** reuse a
   prior completion to re-enable indexed reads: restore writer coverage and
   run a new repair under a new stable ID. A local enabled flag cannot prove
   continuous coverage across other processes.

## Uploads and publication

After the upload pipeline verifies the supplied bytes, the relay records
`media_uploaders` through community write admission. This is independent of
optional audit/upload moderation records. An unposted file is previewable by
its uploader only. Real reuploads may prove possession for another uploader.
Possession authorizes publication; a known URL/hash alone does not. A registered
agent must hold its own upload proof or readable reference; owner proof is never inherited.

The shared publication check runs before common ingestion dispatch (WS and
HTTP, including metadata commands) and before direct workflow persistence.
It uses the same reference extractor as reads, plus structured command URLs.
A durable `media_publications` marker consumes preview authority before
publication dispatch and survives source deletion. A later rejected operation
may conservatively consume a preview; reupload still proves publication
rights. Reuploads also record a boundary when a legacy reference already exists, so later purging that reference cannot revive previews. The marker grants no download access. Both tables are purged during
community deletion, and every writer uses admission.

Deployment-admin feedback attachment reads retain their independent admin
and feedback-row provenance checks. Feedback does not grant community-wide
media access through the ordinary media endpoint.

## Rollout and recovery

1. Before any pod enters shadow, [build and verify the edit-target index](private-media-index-deployment.md).
   Small databases may auto-migrate through 0086: a missing index builds
   within a one-second lock and five-second statement budget, even with data.
   Large deployments disable auto-migration and prebuild concurrently per
   partition before applying 0086 or desired-state schema. A budget failure
   leaves migration retryable; a valid prebuild skips the blocking build.
   Bypassing the schema step can cause lookup timeouts/503 in enforce. Restore
   off, finish index construction/verification, then begin shadow.
   The migrations add plain tenant tables and an index, with no SQL functions,
   triggers, foreign keys or data rewrite.
2. Deploy the new binary on every writer with mode `off`.
3. Restart all writers in `shadow`; inspect
   `buzz_media_read_access_total{mode="shadow",reason="no_ref"}`,
   `reason="not_member"`, `reason="lookup_error"`, `reason="capacity"` and
   `reason="skipped"`, plus
   `buzz_media_publication_access_total`. Exercise avatars, icons, emoji,
   uploads, private messages and old attachments during a staging soak.
   Once all writers record uploaders successfully in shadow or enforce, run the
   [historical uploader import](#import-historical-uploader-records) before
   inventorying pending deletions that need those uploads.
4. Repair unsupported/historical URLs or republish them through an authorized
   uploader before restarting every serving pod in `enforce`.

**Enforce prerequisite: upgrade every edit producer.** The updated
`buzz messages edit` resolves the latest live attachment state on the primary and
carries its complete imeta set for kinds 9/40002/40008/45001/45003. For those kinds,
`--clear-attachments` explicitly removes all attachments; later text edits
preserve that empty set. Other channel-tagged kinds keep their original media references after edits,
and the CLI rejects `--clear-attachments` for them. SDK
integrations must use `buzz_sdk::build_edit_with_media` with the latest
effective metadata. The compatibility `build_edit` helper still emits an empty
attachment set and therefore removes attachments on kinds 9/40002/40008/45001/45003. A URL in the
body does not retain access.

Deploy the relay with the [versioned effective-edit
lookup](effective-message-edits.md) before releasing the new CLI. When editing
kinds 9/40002/40008/45001/45003, a new CLI against an older relay aborts without publishing; an
old CLI against a new relay emits empty imeta and revokes attachments on all
five kinds, including diff/forum attachments that previously remained readable.
Other kinds use plain edits without a lookup or a relay-version dependency. The
PostgreSQL regression `cli_successive_edits_preserve_and_revoke_attachments`
exercises the CLI entrypoint through HTTP and checks GET/HEAD, removal, and
mixed-case edit targets.

**Remaining enforce blockers include the separate `block/buzz-app` MCP edit producer
and the active producers listed below.**
Its direct publisher at `src/buzz-mcp/tools.ts` copies the original event's
imeta rather than resolving successive edits. It must adopt effective state
and pass the same removal regression before enabling enforce for its users.
Audit other third-party SDK/direct publishers too; upgrading the CLI alone
cannot change their signed events.

The relay rejects a retaining edit when its signer cannot publish any carried
attachment. Agent ownership does not grant private-channel media access: an
owner outside that channel cannot retain its files. Restore access or explicitly
remove the attachments with `--clear-attachments`; the CLI itself also requires
read access to the original. Concurrent edits remain ordered by `(created_at,id)`;
coordinate writers when attachment changes overlap. There is no compare-and-swap
precondition on message edits.

This client change has no feature flag. Observe
`buzz_media_publication_access_total{mode="shadow",reason="denied"}` before
enforcement. Roll back the CLI by reverting its release; retain the additive
relay lookup. Rolling the relay back first causes new CLI/MCP edits on all five kinds to
abort without publishing. Already-published imeta edits remain valid; rollback
restores the older relay's media-reference rules, so recheck access before
resuming enforcement.

Buzz evaluates existing signed references directly. A legacy upload with a
retained receipt can recover its uploader proof through the historical import.
An unreferenced file with neither proof nor a recoverable receipt requires
the owner to upload it again before previewing it in enforce mode.
Pre-enforcement references remain authoritative, including a preexisting avatar
that points to the same bytes as a private attachment. Custom historical media
hosts beyond the tenant's current authority require explicit repair.

Roll back policy by restarting with `off`; retain the additive schema and
publication markers. If rolling back to a pre-0086 binary, keep auto-migration
disabled and suspend community deletion: its exact-set deletion catalog does
not recognize the two added media tables, so deletion fails closed. Resume
deletion after deploying a binary whose deletion catalog includes them. Mixed off/enforce serving pods cannot provide revocation.
Shadow/off do not close the original exposure. Shadow authorization lookup failures, including sidecar failures, are counted
without refusing reads. The serving path can still fail if storage cannot supply
bytes. Enforcement fails closed.

Successful media responses, authorized range errors and media denials use
`private, no-store` in all modes, including off. Off preserves the previous
authorization behavior; cache headers intentionally change before enforce to
avoid creating more year-long immutable entries during the preparatory rollout. New
responses therefore increase repeat-download bandwidth. The desktop proxy
passes this policy to the WebView; its local file cache and the mobile client's
local copies can still display previously fetched bytes. Old immutable HTTP
cache entries, files already downloaded, screenshots and copied bytes cannot
be recalled. The guarantee applies to requests reaching the relay; migrating
existing client caches is a separate client rollout concern.

Any authorized member may deliberately republish or reupload bytes into a
readable channel or avatar. Revoking one channel cannot revoke that independent
share. This policy does not prevent authorized recipients from copying data.

Media authorization uses a shared semaphore across database-handle clones,
limited to one quarter of the writer pool, capped at eight lookups. Saturation
waits up to 500 ms before returning authorization-unavailable, counted with
`reason="capacity"`, before pool acquisition. Every Range
request reauthorizes; all events, including emoji lists and sets, have a 512-reference cap, and checks run
sequentially within that connection bound. Missing sidecars reject publication
in enforce mode; shadow counts failures and accepts the write, including stale
avatar metadata edits and upload-proof/publication-marker errors.

In `shadow`, a read does not wait for authorization. The relay serves it and
evaluates the policy in a background task, at most 64 at once per relay
process. A read beyond that is never evaluated and counts `reason="skipped"`.
Treat `skipped` as overload, like `capacity`: both mean lookups could not keep
up, and enforce would refuse or delay those reads. A burst can show no
`capacity` at all while most reads are skipped. Shadow adds no lookup time to
reads, so judge enforce latency from the lookup duration and from the share of
reads counted `capacity` or `skipped`, not from shadow read latency.

Eight slots provide an upper bound of `8 / mean_lookup_seconds` lookups per
second per pod before queueing (for example, 20 ms means about 400/s; 100 ms
means about 80/s). A smaller writer pool reduces that bound proportionally.
These are capacity calculations, not measured throughput targets. Measure full
request latency and concurrent image/avatar bursts, including all probes,
sidecars and pool acquisition. Keep sustained traffic below the measured bound;
the 500 ms queue absorbs bursts but cannot increase throughput. Each lookup
uses a writer connection and several statements; no-store repeats that work on
every view. The synthetic query-plan times exclude storage/network/pool costs.

During staging soak, abort enforcement if writer authorization acquire p95
exceeds 50 ms for five minutes, event-write acquire p95 doubles its pre-rollout
baseline, or media lookup_error, capacity or skipped reads exceed 0.1% of
requests for five minutes. Investigate query latency, pool utilization and storage errors
before retrying. Shadow failures must be repaired before enforce, since a failed
recording does not establish possession. An off-mode upload omits the live
Postgres uploader row. A later import can recover it if S3 retained a receipt.

Before enforce, every client that uploads avatars with one key and publishes
profiles with another must transfer the actual poster/animation bytes to an
upload signed by the profile key. Owner relationships never inherit possession.
Validate this in each supported client during shadow; upgrading only this
repository's desktop does not migrate other clients. This includes the new
desktop/web app in `block/buzz-app`, mobile, and CLI/plugin integrations that
publish agent profiles: verify their signer and upload flow before enabling
enforce for their users.

The legacy desktop transfers both poster and animation bytes for changed
persona avatars before saving the edit; transfer failures leave the old local
avatar intact. Team and individual agent snapshot imports also transfer selected
target-local avatars before publishing each new agent profile. Imports report
transfer failures in their profile-sync results. Validate all three workflows
against enforce mode before rollout. Unchanged-avatar reconciliation never
borrows the owner's signer.

New managed-agent creation explicitly downloads the chosen target-local avatar
with the captured owner's signer, verifies its image bytes and hash, then uploads
those bytes with the new agent's signer. The agent holds its own possession
proof. The captured community stays pinned through profile publication, even
if the owner changes workspaces during transfer. Automatic reconciliation never
borrows the owner's proof or signer.

Changed-avatar edits refuse the entire save before any transfer when a linked
instance has no usable signing key. The error names affected instances; restore
their keys, or remove/unlink those instances, then retry. The previous persona
and instance avatars remain unchanged, so the same requested avatar is retryable.
Keys may be permanently lost; waiting alone does not repair a lost key.

The relay folds effective attachment state for the same five kinds accepted by
the lookup: 9/40002/40008/45001/45003. CLI and MCP text edits preserve that state;
`--clear-attachments` replaces it with an empty set on all five. After removal,
access through that reference is revoked; another live reference or upload
proof may independently authorize the blob. An older community relay without
the lookup refuses these edits through the new CLI/MCP, so upgrade relays first.

## Historical diff and forum edits

**Readiness blocker:** before enforcement, audit existing kind 40008/45001/45003
originals and every active edit producer. Expanding read folding applies to
stored events, including old CLI edits that emitted no imeta. Upgrading clients
does not repair those signed historical edits. An authorized writer must review
and republish the intended full set; never infer that an empty edit meant to
retain the original's files. No automatic historical rewrite is included.

Run the read-only [preflight query](sql/private-media-edit-preflight.sql), binding
`$1` to a community UUID. For psql, prepare its SELECT as
`PREPARE private_media_edit_preflight(uuid) AS ...;`, then execute
`EXECUTE private_media_edit_preflight('<community UUID>');` inside a read-only
repeatable-read transaction. Use a bounded statement timeout. Each row counts
live added-kind originals with imeta whose selected live edit omits imeta. The
selection uses the same normalized first-valid target, same channel/community,
and descending `(created_at,id)` ordering as the read path. Missing kinds have
zero matches. These are affected references, not necessarily inaccessible blobs:
another live reference or upload proof can independently authorize the bytes.
Partial attachment changes require separate review. No production count is
claimed by this PR.

| Producer | Current behavior and rollout requirement |
| --- | --- |
| Old CLI (through `96af488d`) | Plain edits emit no imeta; on the new relay they revoke diff/forum attachments that previously remained readable. |
| Updated CLI | Resolves the full effective set for all five kinds; explicit clear stays empty. Release after the relay. |
| SDK | `build_edit` emits no imeta. `build_edit_with_media` copies the supplied set; callers must resolve latest state. Third-party callers remain a prerequisite. |
| Legacy desktop chat | Carries rendered attachment state through `submitMessageEdit.ts` and `events.rs`; its local edit selection does not provide the primary lookup's full ordering guarantees. Audit deployed versions. |
| Legacy native generic edit | Copies supplied media, defaulting to empty; no effective lookup. Its forum readers keep showing original metadata and only fold preview suppression. Audit any direct generic callers before enforcement. |
| Mobile editor | `message_actions.dart` passes only custom emoji tags to `editMessage`; no imeta is retained. This remains an uncorrected producer blocker. |
| App MCP | Current main copies original metadata; the paired MCP fix adopts latest state. The fix must ship before enforcement for its users. |
| App UI | `fold.ts` selects the latest edit having imeta, falling back to the original. The UI editor can restore older files after an empty removal; it remains an uncorrected producer blocker. |
| ACP | Edit routing consumes events; generic publication forwards already-built signed events. It does not resolve attachments for producers. |

Source paths are relative to this repository, or to `block/buzz-app` for app
entries. App audit snapshot: `cae3922574`; paired MCP implementation is tracked
in [the counterpart PR](https://github.com/block/buzz-app/pull/2937). This audit
identifies source behavior, not installed versions.

Mode effects are precise: `off` skips reference checks for media reads and
publication. `shadow` evaluates the five-kind policy and records its metrics,
but does not deny reads/publication for policy failures; it also records sticky
publication boundaries best effort. `enforce` denies reads without a current
readable reference and rejects inaccessible carried attachments. Thus historical
empty edits change shadow observations immediately, and deny their superseded
original reference in enforce. Storage and tenant admission still apply in all
modes. The lookup and new CLI behavior apply independently of read mode.

## Import historical uploader records

For uploads made before uploader tracking was enabled, the operator can import
retained S3 upload records into `media_uploaders`. Receipts exist for uploads
where `BUZZ_MEDIA_UPLOAD_RECORDS` was enabled (default off). The command uses
the same `DATABASE_URL`, `BUZZ_S3_ENDPOINT`, `BUZZ_S3_BUCKET` and S3
credentials as user deletion. In that configured environment, run

```sh
buzz-admin media-backfill submit
buzz-admin media-backfill run <request-id>
buzz-admin media-backfill inspect <request-id>
```

Submission fixes the bucket, endpoint, and exclusive cutoff at the start of the
submission second. Plain `submit` includes all retained receipts before that
cutoff. To import only the preceding 30 days, use
`buzz-admin media-backfill submit --last-days 30`. The request saves the day
count and cutoff together. It includes a receipt exactly 30 days before the
cutoff. Alternatively, specify either or both UTC calendar dates on submission:

```sh
id=$(buzz-admin media-backfill submit --st-date 2026-11-01 --end-date 2026-11-03)
buzz-admin media-backfill run "$id" --batch-size 2 --max-batches 1
buzz-admin media-backfill inspect "$id"
buzz-admin media-backfill run "$id"
```

This includes November 1 through November 3. A missing start includes older history.
A missing end includes receipts up to the exclusive submission cutoff, which also
caps a future end date. Explicit dates and `--last-days` are mutually exclusive.
Every resume uses the saved window. S3 keys are grouped by community
and file hash, so the runner still lists the full prefix and checks each
receipt's upload timestamp.

Choose an environment that retained historical upload receipts. Confirm the
database and bucket belong to that environment, then time a small first run:

```sh
time buzz-admin media-backfill run "$id" --batch-size 10 --concurrency 4 --max-batches 1
buzz-admin media-backfill inspect "$id"
```

This reads at most ten listing entries and commits eligible rows. Check the
counters and use deletion preview to verify an eligible historical upload from
that page before expanding the run. List the first ten versions under
`_uploads/` in the same bucket to identify a receipt. The `last_object_key`
field in `inspect` gives the actual last key examined on a nonempty page.
The storage service can include an opaque token in `key_marker`. If every
community was unavailable, recheck the database and bucket before resuming.
On each `run`, `--batch-size` sets the number of entries per S3 listing page
(default 250), and `--concurrency` sets the maximum simultaneous receipt
downloads within a community group (default 1). Both accept 1 through 250.
You can change either when resuming the same request.
Each community group commits its uploader rows and resume position together.

A valid receipt supplies the uploader even if the upload returned an error after
writing that receipt. A delete marker contributes zero rows itself. Every retained
older receipt version behind it still qualifies under the usual date and deletion
checks. Repeated uploads of the same content by the same uploader in a community
add one association. A missing profile alone permits import. A user deletion
fence, destructive request or recorded profile purge can exclude an uploader or
an identifiable agent of that uploader.

The import writes uploader associations only. If an old post or icon was the last
reference to a file and it disappears, the original uploader can preview the file
when no existing publication marker survives. Check a known historical upload in
a [deletion preview](operator-user-deletion-preview.md) before enforcement and
before inventorying pending deletions. Imported rows share the same primary key
as live rows and carry no request ID. There is no per-request undo. Stop a bounded
run and investigate unexpected counts or preview results before continuing.

**Reading progress and recovering from failures**

- `examined` counts listed entries, including delete markers and out-of-window
  receipts. `inserted` counts new uploader associations. `batches` counts
  completed S3 pages. Each invocation of `--max-batches N` has its own limit.
- If a group cannot be imported, the runner checks the community under the
  deletion lock. Missing, tombstoned, quiescing or fenced communities allow
  the cursor to advance. `skipped_community_entries` counts the affected
  entries, and `last_skipped_community` identifies the latest such community.
  The runner prints each skipped community ID and entry count to stderr. To
  retain the list across runs, append stderr with `2>>"$id.log"` on each run.
  Submit a fresh request if a skipped community reopens. Entries added behind a saved
  cursor or after submission also need a fresh request.
- `skipped_unknown_keys` counts entries whose names do not look like JSON
  receipts, such as directory markers. An invalid JSON receipt key, a damaged
  receipt body, a changed mutable version or a read error for an active community
  stops its group by default. Inspect `last_error` for the key and reason. Restore access
  or repair the source record, then run the same ID. For a damaged immutable
  version, preserve it for investigation and use the storage operator's recovery
  procedure to retire that **specific version** and restore a verified receipt.
  A new version or delete marker alone leaves the damaged version in the scan.
  Run a fresh request if the corrected key sorts behind the saved position.
- If the writer rollout was incomplete at submission, fix the affected writers
  and submit again to recover later retained receipts. Uploads missing both a
  live row and a retained receipt require another source of proof or a reupload.

#### Collect failed receipts and continue

To finish the rest of a scan when individual receipts fail, supply a file on
the machine running the CLI. Use the flag on each invocation that should skip
failed receipts. For example, after a strict run stops, resume the same ID:

```sh
buzz-admin media-backfill run "$id" --skip-failed "$id.failed.ndjson"
buzz-admin media-backfill inspect "$id"
```

The runner appends one JSON object per failed receipt version to the private
file and syncs the report before committing that group's cursor. Each line
identifies the request, source fingerprint, community (when recognizable),
S3 key, version, listed ETag for a mutable version, and failure reason.
Empty, malformed or oversized receipts and individually missing or changed versions
qualify. Failures listing the bucket, reading with insufficient permissions,
reaching the storage service, saving the report, or committing to Postgres
still stop the run at the last committed group.

`completed` means the scan reached the end. Check `skipped_failed_receipts`
in the result for how many receipt versions still need investigation. Keep the
report on persistent storage. A retry after the file was synced but before
Postgres committed can repeat a line. Group repeat observations by request,
key, version and ETag. If an interrupted write leaves an incomplete final
line, keep the file and resume the same request with a new report path.
After verifying and repairing the source receipts, submit a fresh request
covering their upload dates. Existing uploader rows tolerate replay.

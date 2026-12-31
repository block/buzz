# Run and recover a user-deletion workflow

**Never stop or restart a relay for user deletion, including rehearsals and production.**

**Phase 2 warning.** During cleanup, relays without write enforcement can still accept writes and uploads from the user and their agents, even after the provider revokes access. After deletion, an old key can reconnect wherever relay admission rules allow it. Relay-side enforcement is planned for Phase 3.

In delete mode with a configured provider, the worker blocks the login, waits for media uploads to drain,
and runs the media, per-community and global cleanup stages. It then deletes the external
login and account and checks outstanding community deletions. Read-only previews
skip both identity stages. Requests submitted before workflow version 4 skip
global cleanup, so their database operator roles, listener registrations and
feedback with no community can remain after completion; see
[Global cleanup](#global-cleanup).
The workflow enforces stage order. Standalone content, account, profile and media
commands also support explicit deletion. Finish the prerequisite stages before
calling a handler directly. Use a disposable database and versioned storage bucket for tests.

For a community owned exclusively by the user and their direct agents, read-only mode records the community ID and the proposed
`would_submit` action. Delete mode submits or reuses a child request for separate approval. Its
`delete_owned_community` stage stays `submitted` while the child is outstanding.
The worker continues through the approved inventory so independent cleanup and
other submissions can finish in the same run. Communities with an outside owner at inventory time take the participation cleanup path.
The approved inventory shows human and agent ownership plus other owner and member counts.
The child request carries that impact in its reason and follows the ordinary community approval and execution process.
For each approved community the worker reads its lifecycle from `communities`. A tombstone
completes the community work. A quiescing or fenced community waits until a rerun observes its tombstone.
A run waiting on community deletion exits with code 3 and prints the outstanding actions. A full
run that completes exits with code 0. Reaching the per-invocation stage limit exits with code 3 and asks the operator to resume. An interrupted run exits with code 130. An explicit `--next-step` may exit 0 after its requested step.

Use the [operator runbook](operator-user-deletion.md) for the preview, deletion approval, execution and verification commands.

Both modes accept `--write-row-ids PATH`. If a report ends in a partial row, keep it and resume the same request with a new report path. A valid run creates a private report or appends to an existing report for the same request and mode.
It records proposals from the stages that actually run, including compound row
keys, file hashes and storage versions. A proposal can precede a failed batch.
Media identifies target uploader cleanup by file hash. The file contains
sensitive identifiers. Each invocation that acquires a worker lease writes an `attempt` record. A retry can select a row again. The regular
`inspect` command reads the saved stage summaries. An ordinary deletion and a
read-only run keep independent progress for the same subject.

## Content batches

For destructive tests, point the command at a separate disposable database and
versioned bucket that receive no other writes. Keep serving processes online.

`content-batches` selects the user plus agents owned by that user **in the target
community**. Ownership in another community does not authorize cleanup here.
The start record reports excluded agent keys with missing or conflicting local
ownership. Every batch rechecks ownership; a change aborts the batch. Former
membership does not prevent cleanup of historical content.

With the configured relay signer, workflow content cleanup also selects private hidden-DM visibility
snapshots (kind 30622) for the user and currently owned agents. A snapshot must be
signed by that trusted relay, have no channel, and have exactly one canonical
`d` tag and one `p` tag matching its stored viewer coordinate. Conflicting,
malformed or untrusted snapshots are left outside the supported scope. Without
the trusted relay key, a read-only result names this omission. Delete runs with outstanding work require a trusted relay key before claiming the request. Rerunning a finished request returns 0 without a key. The CLI uses `--relay-pubkey` first, then the saved signer, then the public key from `BUZZ_RELAY_PRIVATE_KEY`. Selected snapshots and
their dependent delivery records are removed, including historical soft-deleted
rows. DM conversations, other participants' preferences and encrypted message
copies are not selected by this rule.

Content cleanup also removes signed file-metadata publications (kind 1063),
without deleting referenced blobs. Mentions and pending delivery rows are
removed before their source events.

Workflow cleanup deletes owned definitions with no runs, approvals or linked
schedule history, removing each definition and its unused schedule claims in the same transaction.
The complete group must fit `--batch-size` (maximum 100 rows); otherwise planning
fails before deletion. Increase the batch size for a larger group. More than 99
claims on one unused definition requires a separately reviewed cleanup.
Definitions with history and all run/approval rows are retained. For recorded
`event` causes, it clears the signer's saved trigger text and emoji; for recorded
`manual` causes, it empties the caller's input map. It clears the recorded
approver's note. These field changes also apply inside another owner's workflow.
Required trigger fields remain present, and every other field is preserved.
Retained runs, including waiting approvals, will read the cleared inputs if
resumed later. This change does not cancel those runs. The existing signed-event
cleanup of kind 30620 is unchanged; retained definitions here mean database rows.
Missing provenance, malformed input shapes, webhook payloads, execution traces
and errors are not selected. This is partial content cleanup, not a claim of
complete workflow erasure or stopped workflow execution.

Workflow rows use the same bounded preview, fingerprint and retry checks as
other content. New history or schedule claims block definition deletion before
any cascade can occur. No device installations or gateway delegations are deleted.

The handler preserves actual reply ancestry and other users' reactions by erasing
selected messages into structural tombstones. An imported message attributed to
the user (selected through `--relay-pubkey`) always becomes a tombstone, even with
no replies: it keeps its `buzz:import-id` and `buzz:import-channel` tags, without
content or author, so a later import skips it instead of restoring it. If no reply
needs it, its thread metadata and reply links are removed. Those tags
are kept only on messages the trusted relay signed. Plain links, quotes and unmarked
references do not require retaining their destinations. Other authors' signed
messages remain unchanged. Reply parent/root lookups use existing
`thread_metadata` indexes; no new permanent index or migration is required.

For replies without thread metadata, the handler probes the existing tags GIN
index for each selected message ID in lowercase and uppercase. It then uses the
relay's shared parser to distinguish actual replies from ordinary links. It does
not search for all messages marked as replies. Mixed-case references without
thread metadata may be missed; replies with thread metadata use binary IDs and
remain covered regardless of spelling.

This fallback runs during planning and once in each batch that physically deletes
events or erases imported replies, covering both. All probes share one SQL statement and a 10,000-match limit. The
statement may run for 30 seconds during planning, which holds no community
lock, and for one second inside a batch, which holds the exclusive community
deletion lock. A message matching several probes counts several times.
A timeout or overflow aborts cleanup; unusually many references to the selected
IDs may require metadata repair first. These bounds are safety limits, not
measured production latency guarantees.

Each batch installs transaction-local statement and lock timeouts before taking
the community lock. Its planned output is written before locking; the commit
receipt is written after commit. An output failure may leave earlier batches
committed; retry replans the remaining records. A lost database session also
loses the private worklist and causes execution to fail rather than continue
with incomplete checks.

## Code map: worker, policy, and persistence

The worker and user-specific routing live in `buzz-deletion`. PostgreSQL
transactions live in `buzz-db`. Both are libraries in the same CLI process;
there is no additional service or database-side workflow function.

| File | Responsibility |
| --- | --- |
| `buzz-deletion/src/user.rs` | Parse command arguments, call the user/shared stores or worker, print results |
| `buzz-deletion/src/user/worker.rs` | Claim, heartbeat, call transition, dispatch handler, repeat, release |
| `buzz-deletion/src/user/handlers.rs` | Dispatch user cleanup; save outcomes through the shared store |
| `buzz-deletion/src/user/transition.rs` | `UserDeletionTransition.get_next_stage`: recover or choose the next saved position |
| `buzz-deletion/src/user/workflow.rs` | Allowed user stages, result-based branching, community-progress reconstruction |
| `buzz-db/src/store/entity_deletion/mod.rs` | Shared store definition and exports; no stage policy |
| `buzz-db/src/store/entity_deletion/requests.rs` | Read/list/inspect requests and calculate/verify inventory fingerprints |
| `buzz-db/src/store/entity_deletion/approvals.rs` | Persist approval evidence and parent status together |
| `buzz-db/src/store/entity_deletion/leases.rs` | Claim, heartbeat, release, and owner/generation checks |
| `buzz-db/src/store/entity_deletion/stages.rs` | Save handler outcomes and commit stage transitions atomically |
| `buzz-db/src/store/user_deletion/mod.rs` | User-specific store definition and exports |
| `buzz-db/src/store/user_deletion/requests.rs` | Submit user requests and validate user inventory during approval |
| `buzz-db/src/store/user_deletion/inventory.rs` | Validate approved inventory and construct handler inputs |

The common store does not know the names `gate_user`, `purge_media`, `purge_content`, or
`purge_profile`. `UserDeletionTransition` supplies a synchronous decision function
to `EntityDeletionStore.transition_stage`. The store locks the parent and loads
history, invokes that function while still holding the lock, checks the returned
operation against the current lifecycle, applies it, and commits. The decision
function performs no SQL or external work. Returning an error rolls back the
transaction. This avoids a gap between reading state and saving a decision.

The operations are initialize, resume, advance, and already finished. An advance
includes the expected completed stage ID, the decision to retain in history,
and the successor's name, community, and inputs (or no successor for completion).
The store enforces ownership and current-stage preconditions; the user policy
ensures that the chosen destination follows the user workflow rules.

User submission and inventory interpretation are deliberately separate from
common workflow storage, even though they use the same tables. User approval
runs its inventory validator inside the common approval transaction. Media, content,
account and profile handlers apply their planned operations in delete mode. Existing community deletion
continues using its existing implementation.

## The execution contract

```text
approve: save approval, create no stages
run: claim parent request
    get_next_stage(lease, None) → full stage row
    handler(lease, row) → persist status and result
    get_next_stage(lease, Some(row.id)) → full next row, Finished, or WaitUntil
    repeat; release ownership on return
```

The worker owns claiming, heartbeats, shutdown, dispatch, and a bounded execution
budget. It does not inspect handler results, reconstruct community progress, or
choose branches. `get_next_stage` owns all those decisions. Specific rules live
in `user/workflow.rs`; the database transition transaction contains no
stage-name comparisons or two-community requirement.

The handler gets the whole row. `metadata_json.inputs` holds the target and
community input. The dispatcher starts the stage before calling its handler. It saves a successful
result under `metadata_json.result`. On a handler error it saves the stage as
`failed` and the request as `retry_wait`, with the error and retry deadline.

### Durable state

| Record | State |
| --- | --- |
| `entity_deletion_requests` | Inventory/digest, overall lifecycle, lease owner/generation/expiry, heartbeat, retry deadline/error/count, completion time |
| `entity_deletion_approvals` | Operator, time, approved inventory digest; retained separately |
| `entity_deletion_stage_history` | Stage/community, current position, execution status, timestamps, inputs, result, transition decision, predecessor ID |

`is_current` means the workflow's durable position. It does not mean a handler
is presently running. In particular, **completed + current is valid**: the
handler finished, but the transition still needs to be committed.

The handler's success transaction sets `completed`, saves its result and finish
time, and leaves `is_current = true`. The next transition transaction checks the
lease, reloads that result, chooses an allowed branch, clears the old current
flag, saves its decision, and inserts the successor with its inputs. If there
is no successor, it records request completion instead. Those transition writes
commit together; an insertion failure leaves the completed old row current.

Every inserted stage stores `metadata_json.previous_stage_id` (null for the
initial stage). Reconstruction follows this chain, not timestamps or UUID sort
order. It checks inputs against the approved inventory, validates saved
transition decisions, and builds the set of completed communities. A persisted
`community_complete` decision covers a community even when a runtime branch
skipped a stage. Unknown stages, disconnected history, and missing results fail
without inventing progress. Reads are bounded to 10,000 reached stages and
inventories to 1,000 communities.

### Starting, branching, and finishing

Claiming saves ownership while preserving the lifecycle status. Thus a crash
between claim and initialization leaves an approved deletion or inventoried preview with no stages.
The first `get_next_stage` creates the configured initial stage and sets the
parent to `running` in one transaction. A previously started request with no
current row and no terminal outcome is an error, not permission to create a
second gate.

To clean up Buzz data while keeping the external login, add `--skip-account` to `user-deletions submit` before approval. The saved inventory records this choice. Both external stages then record a successful skip, including on resume. The final account stage advances without waiting for `--cleanup-verified`. The login can remain active during cleanup. Buzz still checks the media drain and completes its local cleanup and final review.

Without that option, a matching provider `404 account_not_found` at either stage records the external account as absent. If the account was absent at the block step, the final step requires cleanup verification and skips the delete call. Other errors require inspection.

New requests run `gate_user`, `wait_for_draining`, then `purge_media` across communities.
For each participant the order is `purge_content`, `purge_account`, then
`purge_profile`. For an owner it is `delete_owned_community`. The worker picks
the next uncovered community from the frozen inventory. After the last one, or
straight after `purge_media` when there are none, it runs `purge_global`, then
reaches `delete_account`. After independently verifying the Buzz cleanup for
this request, rerun with `--delete --cleanup-verified`. The worker asks the provider to finish account deletion. A matching
receipt advances the request to `wait_for_completion`. Read-only mode records a
successful skip at both identity stages and advances without contacting the provider. In read-only mode the profile stage
records outstanding prerequisites it observes while previous stages leave rows in place.

The final stage also saves a summary. In delete mode it checks each outstanding
community request. While a child needs approval, execution or intervention, the
parent stays `running` and releases its lease. Inspect the final stage's
`metadata_json.waiting.summary.remaining` for each community, child request ID,
state and next action. Running the same user request again refreshes those
observations. Each community reaching its tombstone completes its existing owned
stage. Once all required stages finish, the final result contains an empty
`summary.remaining` and lists skipped placeholders under `skipped_unimplemented`.
Rerunning an older request that completed immediately after delegation restores
the final review without replaying earlier cleanup.

The worker validates the saved workflow version before execution.
No full execution plan is created upfront.

If the real `purge_db` keeps any of the user's messages in a channel, it must
also keep the user's `channel_members` row for that channel, marked removed. The
relay refuses to open a private channel that has or had a member other than the
sender and the sender's own agents (kind:9002 in `NOSTR.md`), and it finds former
members only through these rows. Without the row, the channel could be opened and
its history, those messages included, made public.

`previous_stage_id` is bookkeeping for uninterrupted execution. It must belong
to this request. After restart pass `None`; the database current row is the
source of truth. An old non-current stage is never transitioned twice.

| Restart point | Recovery |
| --- | --- |
| Before the first transition | Initialize an inventoried preview or approved deletion with empty history |
| During a handler | Resume the unfinished current row after lease takeover |
| After a saved failure | Wait for the deadline, then retry the same row |
| After saved success, before transition | Process the completed current row's saved result; do not rerun its handler |
| After transition commit | Return the saved successor row |
| After terminal commit | A rerun returns success without changing saved state |

A lease lasts 60 seconds and handlers renew it every ten seconds. Handler and
renewal futures are polled independently in the same task, so a renewal waiting
for the handler's parent lock cannot stop the handler from committing. No
detached renewal task survives cancellation. Generation checks reject stale
workers' status, result, transition, heartbeat, and release writes.

This is one request at a time through an explicit CLI command. There is no relay
scheduler or automatic retry daemon. The media handler rescans on retry and treats absent versions as already removed;
external actions still need idempotence or reconciliation: a crash after an external action but before saving
its result may repeat that handler.

## Run against disposable test resources

Build `buzz-admin`, configure `DATABASE_URL` and the `BUZZ_S3_*` variables, and
apply the schema using the operator procedure in [database.md](database.md).
Use a test public key, an isolated test database and a versioned test bucket.
Configure the identity provider for the test environment before a delete rehearsal. Never point these examples at a live account for a smoke test.

The direct command uses the same media implementation without creating a workflow:

```bash
./target/debug/buzz-admin user-deletions media-batches --pubkey "$TEST_PUBKEY" --read-only
./target/debug/buzz-admin user-deletions media-batches --pubkey "$TEST_PUBKEY" --delete
```

To exercise the persisted workflow:

```bash
REQUEST_JSON=$(./target/debug/buzz-admin user-deletions submit \
  --pubkey "$TEST_PUBKEY" --requested-by operator-a)
REQUEST_ID=$(printf '%s\n' "$REQUEST_JSON" | jq -r '.id')
INVENTORY_DIGEST=$(printf '%s\n' "$REQUEST_JSON" | jq -r '.inventory_digest')
./target/debug/buzz-admin user-deletions approve "$REQUEST_ID" \
  --approved-by operator-b --inventory-digest "$INVENTORY_DIGEST"
./target/debug/buzz-admin user-deletions run "$REQUEST_ID" --next-step --delete
./target/debug/buzz-admin user-deletions inspect "$REQUEST_ID"
./target/debug/buzz-admin user-deletions run "$REQUEST_ID" --next-step --delete
./target/debug/buzz-admin user-deletions inspect "$REQUEST_ID"
./target/debug/buzz-admin user-deletions run "$REQUEST_ID" --delete
```

Set `BUZZ_USER_DELETION_IDENTITY_BASE_URL` to the adapter base URL, for example
`https://identity.example.org/adapter`. The worker appends `/v1/identity/block-access`
and `/v1/identity/delete-account` to that base. For local-only deletion, omit all
`BUZZ_USER_DELETION_IDENTITY_*` settings.

The HTTP deadline defaults to 30 seconds. Set `BUZZ_USER_DELETION_IDENTITY_TIMEOUT_SECS`
to a value from 1 to 120 to override it. The worker uses its workload identity. In a
relay pod it uses the relay service account. Configure mutual TLS and permit that
identity to POST to both routes. The client accepts HTTPS, mesh HTTP to a
cluster Service, and HTTP to numeric loopback. It disables redirects, proxies
and automatic retries.

Each call sends the request ID and the saved target key. The block response
must match both and confirm that the login was blocked and access revoked.
The final response must match the request ID and key and confirm account deletion.
The operator's cleanup verification stays local to Buzz. An uncertain access block
leaves an inspection marker. An unconfirmed final deletion records a failed stage
and a retry deadline. Once due, an explicit `--delete --cleanup-verified` retries
the original request and key at the recorded provider. Verify that the key still
identifies the original account or that the adapter can confirm its absence.
Prevent reassignment during the attempt if the adapter does not bind requests to
an immutable account. If a saved stage is unrecognized or the block receipt cannot be tied to the
configured provider, the worker stops before contacting the provider again.
A saved `delete_account` result with a matching deletion receipt advances to
final review without another call.

Approval creates no stages. The first delete step saves the verified block receipt
for `gate_user` and advances to `wait_for_draining`. The second step checks
current upload tickets for the user and their agents. Active matching tickets
or tickets with an unknown uploader keep the stage current. The worker records
counts in `metadata_json.waiting.activity`, releases its lease, and exits with
code 3. Rerun the same request to check again. When the tickets clear, the
worker advances to `purge_media`. Requests that already committed the older
transition to media resume from their saved position.

The routing requires saved gate success before media, and saved media success
before community cleanup. For a stage with a scheduled retry, fix its reported error and rerun
the same request after its retry deadline. An uncertain access block stays paused for inspection. Reuse the same report path to append the next attempt.

```bash
./target/debug/buzz-admin user-deletions run "$REQUEST_ID" --delete --write-row-ids rows.ndjson
```

The worker resumes the saved stage and skips handlers recorded as completed.

`--next-step` executes one handler, transitions, and releases the lease. Without
it, an invocation executes up to 100 handlers. The worker prints an inspection
JSON document; media's file report goes to stderr. The direct command prints the
file report on stdout. Each file has its hash, filename when present,
keep/delete decision, versions, and outcome counts; uploader lists are omitted.

Ctrl-C releases the worker lease; after an abrupt kill wait for lease expiry.

## Shared agent discovery

Media, content, account, and profile cleanup use the same discovery utility in
`buzz-db/src/store/user_deletion/agent_ownership.rs`, including account scope
capture. It normalizes the human key, reads current direct ownership from
`users`, and retains `(community_id, agent_pubkey)` pairs. It does not infer
ownership from membership, recurse through agents, or exclude deactivated
profiles. A missing profile grants no agent cleanup authority.

Every invocation and retry discovers again. Content, account, and profile
handlers use the utility inside their existing batch transactions with row
locks when rechecking ownership. Profile cleanup compares against the identities
that remain after its own committed batches. Media discovers once per invocation
and uses that snapshot through inventory and deletion. Concurrent writes can invalidate this snapshot.

Discovery preserves each caller's existing limits: media, content and profile
allow 10,000 distinct identities including the human; account discovery allows
10,000 agents. Account scope capture retains its existing total-key bound.
Media retains every owned community for each selected agent. Ownership profiles must
remain until all dependent cleanup completes; profile removal goes last.

Media has no separate cap on `(community_id, agent_pubkey)` pairs. One agent can
contribute a pair for every community where the human owns it, so the identity
limit does not bound the pair count. These pairs are retained in memory, including
the storage-matching hash set, and the full pair arrays are sent with each media
candidate-page query. They are outside the inventory budget described below;
memory use and query payload size grow with the number of owned agent profiles.

## Media discovery and remaining limits

Every invocation and retry fetches the human's current directly owned agents
from `users`, retaining each `(community_id, agent_pubkey)` pair. The human's
own uploads are global targets; an agent's uploads are targets only in communities
where that human currently owns it. A missing profile or a different owner in
another community does not authorize cleanup there. Ownership rows must remain
until media and other dependent handlers finish.

Preview and deletion discover candidates from the relay's `media_uploaders`
and `media_uploaded` audit records. By default, preview uses only PostgreSQL.
It reports file hashes and sharing decisions without inspecting S3 versions.
By default, deletion looks for upload receipts for each candidate across all S3
communities. An outside uploader’s receipt protects the shared blob even when
PostgreSQL has no record of that community for the hash.

Set `BUZZ_MEDIA_INDEXED_DELETE=true` to enable indexed deletion after verifying
coverage of historical and ongoing uploads. In this mode, a known outside uploader protects the file with zero S3 requests.
For each remaining hash, the worker lists its blobs and looks up receipts and metadata
only in communities recorded for that hash in either database source. A validated
receipt from an outside uploader also protects the file. Communities absent from
both sources can have unobserved receipts or metadata. If the only evidence of an
outside uploader is a receipt in such a community, indexed deletion can erase
the shared blob.

The worker rechecks database sharing before deleting each page of files. Uploads
that arrive after this check can still race with deletion. Indexed deletion sends exact object
versions in batches of up to 1,000 across files, checks each acknowledgement, and
removes a file's uploader rows after its storage work succeeds. A retry lists the
versions again. Successful empty listings allow a pending database cleanup to finish.

Set `BUZZ_MEDIA_FULL_S3_SCAN=true` to discover historical claims across the bucket.
This setting takes precedence over `BUZZ_MEDIA_INDEXED_DELETE` for preview and deletion.

With historical S3 discovery, candidate hashes come from `media_uploaders`, `media_uploaded` audit entries,
and storage upload claims. A bounded database query combines candidate discovery
with outside-uploader classification. Storage-only candidates receive the same
hash-restricted database check in batches. Current membership is not a safe
history filter: relay membership rows can be deleted on departure.

Sharing checks span all communities for the selected hashes. Any outside
uploader in either database source or an upload-record version protects the
file, including the same agent's uploads in an unowned community. No per-file
owner-list query is made. The report retains its deduplicated `target_pubkeys`;
community ownership is used internally for every media decision.

Historical S3 discovery scans `_uploads/` for target claims, then reads candidate
claims in a second `_uploads/` listing to protect outside claims encountered
before a target claim. Blob and thumbnail versions are listed by `{hash}.`
prefix, never by an empty bucket prefix. A separate `_meta/` listing covers
sidecars, including ones whose community is absent from current membership or
upload claims. Unrelated Git objects and unrelated blobs are not listed.
The metadata namespace scans remain proportional to their namespace sizes.

All evidence and exact version IDs are collected before deletion begins.
Each listing is bounded to 100,000 pages of at most 1,000 entries. The disposable
in-memory inventory has a 128 MiB accounting budget and a 250,000-entry cap
across candidates, filenames, object versions, and listing markers. Accounting
includes inline data, string bytes, and a conservative 256-byte tree/allocator
allowance per entry. Individual fields and serialized version records are
limited to 16 KiB. The budget is not a process RSS limit: bounded listing/report
pages and database/HTTP clients allocate separately. It replaces the former
1 GiB disk inventory, so large jobs may reach capacity sooner. Exhausting a
limit aborts before mutation, with a capacity error; no partial inventory is
used for deletion. Retries rebuild discovery from PostgreSQL and storage.
Unversioned exclusive objects also abort. Upload claim objects are deleted
last, and the target's database uploader rows are removed only after that
file's storage processing succeeds, so a partial failure can be retried.

Shared files retain storage claims and audit history, even after the target's
uploader rows are removed. Those historical claims can protect a blob after
both uploaders have left; claim retirement is not implemented here. A bare blob
with no surviving attribution cannot be assigned to a user by this handler.

## Index rollout

Migration 0092 adds uploader/hash and hash/uploader indexes to `media_uploaders`
and equivalent partial indexes for `media_uploaded` audit entries. Existing
community keys remain unchanged. Apply schema before deploying the cleanup code.
The migration builds missing indexes under a 1-second lock timeout and a
5-second statement timeout and verifies pre-existing definitions and validity.
It does not refuse populated tables merely because they contain rows.

Large deployments with auto-migration disabled can prebuild the exact indexes
outside a transaction, following [thread-window-deployment.md](thread-window-deployment.md):

```sql
CREATE INDEX CONCURRENTLY idx_media_uploaders_actor_hash
  ON public.media_uploaders (pubkey, sha256);
CREATE INDEX CONCURRENTLY idx_media_uploaders_hash_actor
  ON public.media_uploaders (sha256, pubkey);
CREATE INDEX CONCURRENTLY idx_audit_media_actor_hash
  ON public.audit_log (actor_pubkey, object_id) WHERE action = 'media_uploaded';
CREATE INDEX CONCURRENTLY idx_audit_media_hash_actor
  ON public.audit_log (object_id, actor_pubkey) WHERE action = 'media_uploaded';
```

Then apply the migration, which verifies the indexes without rebuilding them.
A failed concurrent build must be inspected and repaired before retrying.
These additive nonunique indexes remain compatible with old relay writes.
The normal sqlx migration-version rollback constraints still apply: recover
with a corrected binary retaining the migration history, rather than deleting
migration records or changing checksums. Workflow requests and history are
retained for inspection; this scaffold has no automatic retention job.

### Uploads between the gate and media cleanup

Apply migration 0111 before upgrading upload-serving relays. Each upgraded relay
checks for the uploader column at startup. Once every upload server is upgraded,
allow older tickets with unknown uploaders to finish or expire before starting
deletions. An active ticket with an unknown uploader holds the workflow at the drain.

In Phase 2 the block receipt confirms that the provider revoked access. The
drain can see committed upload tickets. A relay without write enforcement can
still admit a new upload after the drain checks. Phase 3 relay enforcement
must coordinate admission with ticket creation on every serving replica so an
upload admitted just before the block has a visible ticket or is refused
before writing.

The drain counts the user's own tickets and tickets from agents they currently
own in the upload's community, matching media cleanup's ownership rule.
If a blocking ticket is active, the worker exits with code 3. Keep the gate
closed and rerun the same request later.

## Global cleanup

`purge_global` removes the target's deployment-wide rows: their database
operator or moderator role, operator-listener registrations naming them as
listener or target, and all feedback they submitted, including feedback with
no community. It runs the same operations as
`buzz-admin user-deletions account-batches --global` and covers only the human's
key; agents' global rows stay until their ownership is established separately.

Only requests whose saved inventory has `workflow_version: 4` run it, because
role revocation must be part of the plan the operator approved. Requests saved
as version 2 or 3 keep their original path, whenever they are approved or
resumed. Their `delete_account` warning lists the three skipped tables as
`not_in_plan`, so the operator sees them before verifying cleanup, and their
final summary sets `global_cleanup_not_in_plan: true`. To clean their global
rows, run the standalone command, or submit and approve a new request before
starting deletion.

In delete mode the stage records the relay's signing key
(`BUZZ_RELAY_PRIVATE_KEY`) as the revocation actor; `--relay-pubkey` is used
only when no signing key is configured. It records the request ID in
`relay_operator_audit.deletion_request_id`, in the same transaction as the role
removal, so a retry after a crash neither loses the link nor revokes twice. It
refuses a target listed in `RELAY_OPERATOR_PUBKEYS` or `RELAY_OWNER_PUBKEY` in
the worker's environment until that configuration is removed; it cannot see
other relays' configuration, so check those yourself. Like the standalone
command, it refuses to remove the target's role, operator or moderator, unless
another operator remains in the database. An operator set only in relay
configuration does not count. Add a database operator, then rerun. A batch limit
stops the stage before it completes. In delete mode, rerunning continues from
the remaining rows.

A read-only preview restarts from the first row on every run, so if it reaches
the limit, rerun it with a higher `--max-items`. It skips feedback in
communities whose `purge_account` already counted it. If the worker's
environment lists the target as an operator, the preview prints a warning and
saves it in the stage result, because deletion would stop at this stage.

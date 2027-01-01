# Trace Schema (`buzz-conformance`)

Schema version: **1** (`SCHEMA_VERSION` in `src/lib.rs`).

This document is the contract between the relay's emitter and the
independent replay checker. It is grounded in
[`docs/spec/MultiTenantRelay.tla`](../../docs/spec/MultiTenantRelay.tla)
and the runtime-formal-compliance skill. If you change the schema, this
file changes in the same commit.

## North star

> Don't ask "did the model pass." Ask "did the running code emit a trace
> the model accepts."

The relay emits one `TraceStep` per decision at the ingest/auth/read
seam. The checker replays the trace against a Rust re-implementation of
the spec's `Next` relation — it does **not** call any production
reducer.

## What a step looks like

```jsonc
{
  "schema": 1,
  "action": { /* TraceAction — see below */ },
  "state": {
    "resolved_community": "<uuid>",      // from TenantContext::community()
    "bound_host":         "<host str>",  // from TenantContext::host()
    "actor":              "<16 hex>"     // first 16 hex of authed pubkey
  }
}
```

`state` is *projected* state, not raw state. Concretely:

| Field | What it carries | What it does NOT carry |
|-------|-----------------|------------------------|
| `resolved_community` | server-resolved community UUID | client-claimed `h` tag, event id, payload |
| `bound_host` | opaque host string from the resolver | raw `Host` header bytes |
| `actor` | first 16 hex chars of the authed pubkey | private key, NIP-98 token, signature |

The `actor` prefix is a *hash already* from the client's POV (Schnorr
X-only) — so the prefix discloses nothing the relay's existing logs
don't already. This avoids dragging a hash dep into observability code.

## Actions

The `TraceAction` enum mirrors the spec's `Next` relation
(`MultiTenantRelay.tla:933+`). Each variant is documented with the
exact spec line it grounds in.

### Write seam

- **`write_insert { msg_id, channel, claimed_community }`**
  spec: `WriteInsert` (line 514). A successful per-channel insert. The
  row's community is `ChannelCommunity(channel)` per spec — the checker
  looks it up from the model, so there is no `row_community` field on
  the action. `claimed_community` is recorded so the checker can bite
  when the client's `h` tag disagrees with `ChannelCommunity(channel)`.

- **`write_insert_global { msg_id, claimed_community }`**
  spec: `WriteInsertGlobal` (line 562). Channel-less write (DM,
  gift-wrap, etc.). The row's community is derived from `bound_host`
  via the host-community map; no `channel` field. `claimed_community`
  recorded for the same reason as above.

- **`write_duplicate { msg_id, channel, claimed_community }`**
  spec: `WriteDuplicate` (line 612). The DB returned "already present";
  no row was added. No `row_community` because no row was produced.

### Read seam

- **`auth_check { channel, claimed_community, verdict }`**
  spec: `AuthCheck` (line 794). M2/M8 target this action. The checker
  enforces that `Allow` requires the channel's community ==
  `resolved_community` (the host-channel fence) AND the actor has scope
  for that channel.

- **`read_message_rows { channel, row_communities }`**
  spec: `ReadMessageRows` (line 643). Bulk read returning candidate
  rows. `row_communities` is a non-deduped `Vec` — the checker must see
  every leaked label, not the set.

- **`read_by_id_rows { channel, row_communities }`**
  spec: `ReadByIdRows` (line 681). The search lane emits this for each
  refetched hit. Modeling search as `read_message_rows` (candidates) +
  `read_by_id_rows` per hit makes the per-hit re-auth visible to the
  checker.

- **`read_host_feed_rows { row_communities }`**
  spec: `ReadHostFeedRows`. Kinds-only feed read derived from
  `bound_host`.

### Error seam

- **`sanitized_error { reason }`** where `reason ∈ { restricted,
  invalid, server_error }`. spec: `Inv_SanitizedErrors`, M6 mutation
  (line 778). The alphabet is **closed**: if `IngestError` ever grows a
  fourth variant, `sanitized_reason_for` (in
  `crates/buzz-relay/src/conformance/mod.rs`) goes non-exhaustive and
  CI catches it.

### Coverage breach

- **`impl_bug { kind }`** is not a spec action — it's a runtime witness
  that a critical seam exited without recording any other action. The
  checker treats it as a coverage breach and fails closed. Emitted by
  `EmitGuard::Drop` when the seam's counting tracer saw zero emits.

## Three projection rules that are load-bearing

These are the places a buggy relay could emit an in-spec trace if you
normalized away the violation. The checker assumes you *did not*.

1. **`claimed_community` is recorded separately from
   `resolved_community`.** If they ever disagree, the spec says
   "resolved wins"; the trace must show both so M2 (claimed-driven
   auth) can bite.

2. **`row_communities` is a `Vec`, not a `Set`, and is not filtered to
   the resolved tenant.** If two rows in the result set belong to
   different communities, the checker must see both labels — otherwise
   it cannot fail closed on `Inv_ReadConfinement`.

3. **`SanitizedReason` is a closed alphabet of three.** The relay's
   `IngestError` variants map 1:1 onto it. A fourth variant is a CI
   failure, not a silent bucket.

## Where the emitter lives

| File | What it emits |
|------|---------------|
| `crates/buzz-relay/src/conformance/mod.rs` | helpers + `EmitGuard` + `sanitized_reason_for` |
| `crates/buzz-relay/src/conformance/tracers.rs` | `NoopTracer` (prod default), `JsonlTracer` |
| `crates/buzz-relay/src/handlers/ingest.rs` | `AuthCheck`, `WriteInsert`, `WriteInsertGlobal`, `WriteDuplicate`, outer-wrapper `SanitizedError` |
| `crates/buzz-relay/src/handlers/req.rs` | **held back** — additive patch for integration onto Max's req.rs work |

## Where the checker lives

| File | What it does |
|------|--------------|
| `crates/buzz-conformance/src/lib.rs` | schema + `Tracer` trait |
| `crates/buzz-conformance/src/transitions.rs` | spec `Next` re-implementation |
| `crates/buzz-conformance/src/checker.rs` | replay engine: `IllegalTransition` / `StateMismatch` / `NonInterference` / `CoverageBreach` |

## Failure modes — what makes the gate bite

`check_trace` returns `Err(CheckError)` on any of:

- **`IllegalTransition`** — the action is not permitted from the
  current model state (e.g. `AuthCheck { verdict: Allow, claimed != resolved }`
  — M2/M8 territory).
- **`StateMismatch`** — `state_after` disagrees with the bootstrapped
  model (resolved community / bound host / actor reassigned mid-request).
- **`NonInterference`** — `row_communities` includes a label other than
  `resolved_community` (`Inv_NonInterference` / `Inv_ReadConfinement`).
- **`CoverageBreach`** — an `ImplBug` step was recorded, or a
  scenario-required action never appeared, or the trace was empty.

Each failure mode has a unit test in
`crates/buzz-conformance/src/checker.rs::tests` proving the gate bites
when you'd want it to.

### Desktop Git authentication in enforce mode

The live harness isolates one lap, records its upstream HTTP request count before
authentication (including refusals), and captures two JSONL files. Run
`cargo run -p buzz-conformance --bin git-auth-replay -- PROVIDER_JSONL RELAY_JSONL EXPECTED_REQUESTS`.
The package test runner exercises the same executable with committed fixtures.

- Desktop emits `issued {event_id, scope_repo, scope_op}` before returning a
  proof. The canonical absolute repo root and Git service come from the stored
  handle used in the signing decision.
- Relay emits `begin {request_id}` at ingress and
  `decision {request_id, event_id, repo, service, nip98_ok, fi_ok, nip98_pubkey, fi_pubkey, proofs_accepted}`
  from the decision. A true `proofs_accepted` records successful authentication.
  Repository authorization runs afterward and can still refuse the request. Repo and service describe the routed request. A refusal
  may have null repo, service, event ID or unavailable public keys. Acceptance
  requires equal 32-byte lowercase hex keys from the NIP-98 signer and FI
  assertion subject. Each field comes from its own verified evidence. A guard dropped before recording
  the outcome emits `missing_decision {request_id}`.
- Each object has an `action` discriminator. Services are `git-upload-pack`
  or `git-receive-pack`. The public NIP-98 event ID joins the two files.
  Headers, signatures, tokens and pack data stay out of both.

## Git land seam (`src/git_land.rs`, `LAND_SCHEMA_VERSION` = 4)

A separate schema from the ingest seam above, replayed by
`check_land_trace` against the row protocol of
[`docs/spec/GitGovernanceLand.tla`](../../docs/spec/GitGovernanceLand.tla)
and the authority rules of `CreditedRole`/`ViaGrant` in
[`docs/spec/GitGovernance.tla`](../../docs/spec/GitGovernance.tla). One
JSON object per line: `{"schema_version": 4, "action": {...}}`.

| Action | Emitted by | Carries |
|---|---|---|
| `commits_verified` | `land.rs` `Trace::decide`, before each read decision | push, ref, one outcome per observed commit |
| `decide` | `land.rs` `Trace::decide`, one per ref | push, repo, ref, tip, actor, `read_version`, verdict, `valid_until`, evidence, `counted_checks`, `checks`, **`authority`**, **`command`**, `signatures` |
| `land` | `Trace::land` | refs, `cas_version`, `swapped_at`, won/lost |
| `receipt` | `Trace::receipts`, after commit | verdict, evidence, checks, `signers`, `signatures_complete` |
| `evidence_admitted` | the check append path, after commit | statement, `repo_version` |
| `read` | `reads::decide` / `decide_in` | repo, actor, door (`fetch`/`state`), `read_version` (`null` = no row held), **`authority`**, outcome (`shown`/`refused`/`moved`) |
| `cap_set` | the lap or test that wrote a floor or labels document, after commit | repo, the ceiling now in force |
| `pointer_observed` | fixtures only | the stored refs |
| `impl_bug` | `LandGuard` drop with no step | seam name |

v2 ([#10316](https://github.com/block/buzz/pull/10316)) adds `authority`, `command`, `read` and `cap_set`; v3 ([#10326](https://github.com/block/buzz/pull/10326))
adds `evidence_admitted` and the check inputs below; v4 ([#10319](https://github.com/block/buzz/pull/10319)) adds
`commits_verified`, `decide.signatures` and the receipt's `signers` and
`signatures_complete`, described under commit signatures. Every field
is required on the wire, including the nullable ones: an emitter that
forgets one fails to parse rather than reading as a default.

`authority` is the raw input the decision read, from its own snapshot,
never the role the relay credited:

```jsonc
{"state": "unavailable"}   // decided before authority was read
{"state": "read", "admitted": true, "own_role": "none",
 "owner_role": "admin",    // null: not an owned agent
 "grant_level": "member",  // the live grant on the route decided, before any cap
 "cap": "guest"}           // the floor's ceiling for this repo; "admin" when uncapped
```

`own_role` and `owner_role` are channel roles: `none`, `guest`, `member`,
`admin`, or `writer`, a key that may post in the channel but not read it.
`grant_level` and `cap` are ranked levels and never `writer`; a trace that
says otherwise fails to parse.

The checker credits `none` unless admitted, and `none` to a writer key
whatever its grant, else `max(own_role, min(owner_role, grant_level, cap))`,
the grant arm only for an owned agent, where a writer owner ranks as
`none`. The own-role arm ignores the cap, so a direct member is untouched
by it.

`command` is what the decision was asked to permit, so the checker can
recover the role it needs (`baseline` and `Req::AdminPush` in
`buzz-git-gate`):

```jsonc
{"op": "unavailable"}      // refused before the command was read
{"op": "push", "create": false, "delete": true, "fast_forward": false,
 "is_branch": true, "admin_push": false}  // admin_push: an AdminPush rule governs the ref
{"op": "settings"}         // the default-branch land: admin, even as a no-op
```

A create, or a fast-forward of a branch that is not a delete, needs
member unless `admin_push`; everything else needs admin.

### What fails

- **IllegalTransition:** an `allow` whose credited role is below what its
  `command` needs, or whose `command` or `authority` is `unavailable`; a
  `read` shown below guest, on `unavailable` authority, or with no row
  held; plus the v1 land rules (land without an allow, an undecided tip,
  a receipt that differs from its decision).
- **StateMismatch:** a `read` refused on `read` authority that credits
  guest or more; a `decide` or `read` whose `cap` differs from the last
  `cap_set` for its repo; a land whose `cas_version` differs from the
  decision's `read_version` or that swapped at or after `valid_until`; a
  pointer that moved with no won land.
- **CoverageBreach:** an `impl_bug`, a decision with no receipt, a
  required action kind that never appeared, or an empty trace.

A floor write, which sets the `max_grant` ceilings, bumps no repository's
`authority_version`; a repository's labels write does
(`fence_authority_write` in `buzz-db/src/store/governance.rs`). So
`read_version` cannot show a ceiling made stale by a floor write;
`cap_set` is the witness that can, for either kind of write.

Fixtures: `tests/fixtures/git_land_*.jsonl`, built in
`tests/git_land_fixtures.rs` and compared byte for byte
(`BUZZ_CONFORMANCE_UPDATE=1` to regenerate). [#10316](https://github.com/block/buzz/pull/10316) adds
`git_land_cap_lowered.jsonl` (good) and `git_land_bad_{stale_cap,
over_cap_allow,member_capped_delete}.jsonl`.

### Check evidence (v3)

Version 3 adds check admissions and check inputs on `decide`.

- `evidence_admitted { statement, repo_version }` records a committed check
  append. The version comes from the admission transaction's exclusive repo
  fence. An event-id replay, a re-signed duplicate of a run's status, a
  pending statement after a terminal, or a refusal creates no append.
  Arm the admission guard on the check append path so a committed append
  without an action produces `impl_bug`. A scenario expecting an append
  also requires `evidence_admitted` when it calls the checker.
- `statement` carries the audit sequence `seq`, producer label, check name,
  signed subject, run, and status. The subject carries community, repository,
  destination ref, head, base, context, and `merge_oid`. The latter is
  required on the wire and is null outside merge context. A run encodes as
  `{"type":"signed","run":17}` or `{"type":"legacy"}`. Signed runs range from
  1 to 2^53−1. Status is pending, passed, or failed. Legacy admissions
  are commit-context passes or failures. Each has its own audit sequence
  and ranks below every signed run for that producer, check and subject.
- `decide.checks` is required. Its `state` is `read` or `unavailable`.
  The read variant carries the community, observed base, effective
  `requirements`, and `statements` read under the decision fence. Each
  requirement carries its check name, context, and required `producers`
  array. The array may be empty. Preserve the pending and terminal rows of
  each producer's current run. The surrounding decision has the repo, ref,
  proposed published tip, and `read_version`. Unavailable is valid only
  for a denial with empty credits. Evaluation with zero required checks
  still records `read`.
- `decide.counted_checks` identifies the results counted by audit sequence.
  `receipt.checks` identifies what the durable receipt stored. Read each from
  its own result. Copying either set from the other hides a receipt mismatch.

A commit check binds the proposed tip. A target check also binds the
destination ref and observed base. A merge check binds the destination
ref, observed base, and proposed tip as the merge OID. The signed head
is provenance in merge context. The highest signed run for each producer
and bound subject takes precedence over older signed and legacy runs.
For legacy history, the greatest audit sequence takes precedence.

A check is met when at least one authorized producer's current run
passed and every authorized producer whose run is present passed. A
trusted producer with no recorded run does not block a pass. A policy
pin narrows the authorized set before it reaches replay. A requirement
with an empty set is unmet. Replay compares the computed credits with
the recorded set and rejects an allow with any unmet requirement.

Admission and decision actions may emit out of order. Replay compares
`repo_version` with `read_version` for the same repo and community. A
matching admission visible at that version must appear in the decision
snapshot, unless the snapshot carries a higher run for that producer
and bound subject. An admission after that version cannot appear.
When two actions describe the same audit identity, they must carry the
same statement. Missing current rows, future rows, and identity changes
are state mismatches. Conflicting terminals, extra rows from idempotent
submissions, and incorrect credits are illegal transitions.

### Commit signatures (v4)

Version 4 adds commit signature facts. They cover
each ref's gained commits (`new ^old`), including all reachable commits
when a ref is created. The relay budgets 10,000 commit entries per ref
and 50,000 across the push's per-ref walks. A later ref whose gained
history exceeds the remaining allowance has `walk_complete: false`,
and once the push budget is spent every later ref that may gain commits
does too, without a walk; a deletion stays complete with nothing gained.
Earlier completed walks keep their coverage. A commit object over 1 MiB
is `unreadable`.

- `commits_verified { push, git_ref, commits }` carries one object
  outcome for each observed commit. Each value is tagged by `type` and
  is `verified { signer }`, `unverified` (readable, with an absent or
  invalid NIP-GS signature), or `unreadable`. Record even an empty map
  for a read decision.
- `decide.signatures` is tagged by `state`. `unavailable` is reserved
  for denials that credit no approvals or checks and have no preceding
  verification action for the ref. `read` carries these required fields.

  | Field | Source |
  |-------|--------|
  | `introduced`, `walk_complete` | Observed IDs and completion from the per-ref walk, independently of verification. An incomplete walk may report zero IDs. |
  | `requires_signed` | Whether the applicable policy snapshot requires signed commits for this ref. |
  | `status`, `signers` | Actual gate signature status (`all_signed`, `unsigned` or `incomplete`) and signer exclusions. |
  | `approval_actors` | Candidate approval IDs and their actor labels before the signer exclusion. |
  | `owners` | Recorded immediate owner edges from the land snapshot, including an entry for each candidate approver and each key visited from a verified signer. Values use the `state` tag: `owned { owner }` or `unowned`. |

  Match every verification record to its decision by push and ref. Use
  the same stable labels for commit IDs, approval IDs, and keys on every
  action that references them. Emit no commit bytes, signature armor,
  owner attestation, conditions or credentials. A default-branch change
  traces an empty, complete read for the metadata pseudo-ref `HEAD`.
- `receipt.signers` carries verified signer labels before principal
  resolution. `receipt.signatures_complete` records completeness. Project
  both from the serialized audit detail. For an evaluated ref, absent
  receipt fields represent an empty signer list and complete coverage.
  For an unavailable decision the trace fields are empty and false.

Replay compares the walk IDs with the verification keys. Coverage is
complete when the walk finished and every observed object was readable.
A complete, empty walk satisfies the signed-commits requirement. With
incomplete coverage an approval cannot count and a ref that requires
signed commits cannot allow. Replay computes the expected signature
status from the walk and object facts. It follows recorded owner edges
from each verified signer, including the signer itself and every owner
visited, before comparing gate exclusions and judging counted
approvals. Replay also checks the receipt against the raw verified
signer labels and the computed completeness.

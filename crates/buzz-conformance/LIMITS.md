# Limits of the runtime conformance gate

The runtime conformance harness is **not a proof.** It says only this:
*for the executions that actually ran with tracing on*, the relay's
ingest/read decisions matched a trace the spec accepts. Coverage is
exactly the set of code paths exercised — no more, no less.

This file says what the gate **doesn't** catch, so reviewers and
operators don't read more into a green run than is there.

## Scope

The harness is wired only at the **ingest/auth/read accept-reject
boundary** in `crates/buzz-relay/src/handlers/{ingest,req,event}.rs`.
That boundary was chosen because:

1. It is where tenant-derived decisions become observable behavior.
2. The spec's `Next` relation is written in those terms.
3. Every other layer (DB filter SQL, Redis pubsub, S3 metadata) is
   downstream of a decision made here.

Decisions made elsewhere — for example, a buggy SQL `WHERE` clause that
silently returns cross-community rows — surface here only if the
projection reads enough of the row to notice. See §"What it does NOT
catch" below.

## Coverage is execution coverage

The gate validates traces from executions you ran. If an unsafe code
path never executes during a CI run, the gate is silent about it. This
is why coverage breach is load-bearing: an entry to a critical seam
that doesn't emit *any* action records `ImplBug`, which fails closed.

But coverage breach can only fire on **paths the harness was armed
on**. If a new endpoint is added that bypasses `EmitGuard::arm`, the
gate is blind. New endpoints touching the tenant boundary MUST arm a
guard at entry — that's enforced by code review, not by the harness.

## What it does NOT catch

- **DB layer leaks the projection doesn't read.** The projection for
  `read_message_rows` and `read_by_id_rows` records a `row_community`
  per returned row. How the emitter computes that label is the design
  question for the held-back req.rs patch — the honest options are
  per-row channel→community lookup, or recording the resolved community
  uniformly (which makes the gate decorative for read confinement).
  The choice is Eva's review call before fixtures land. Until then,
  the read-seam half of the gate is **not yet armed**.

- **Cross-pod leaks.** The harness traces one process. A multi-pod
  leak (NIP-98 replay across pods, fanout to the wrong pod) shows up
  here only on the pod that observes the leak. Cross-pod attacks are
  Sami's adversarial lane, not the conformance gate's.

- **Time-bounded properties.** The spec is untimed; the gate is
  untimed. A bug that only shows up under high concurrency or specific
  ordering is in scope for perf/red-team, not for trace conformance
  (unless it surfaces as an `Inv_NonInterference` violation in the
  trace, which is the only thing the gate watches for).

- **Pubsub fan-out.** Fan-out is **not** a spec action (see the
  docstring in `event.rs`). A leak in fan-out shows up in the
  **receiver's** ingest/read trace, not in the publisher's emit.

- **Type-level fence violations.** `CommunityId` having no `From<Uuid>`
  is enforced by the Rust compiler, not by this gate. If somebody adds
  `From<Uuid>` for `CommunityId`, the production fence is broken and
  this gate won't say so.

- **Spec bugs.** The checker re-implements the spec; if the spec is
  wrong, both pass. Spec correctness is the proof obligation of
  `docs/spec/MultiTenantRelay.tla`, machine-checked by TLC.

- **Git land seam: what the v2 cap rules do not see.**
  - `cap_set` comes from the lap or test that made the write, not from
    the production floor and labels writers. A relay path that changes a
    ceiling with no test around it records nothing, and the checker
    cannot tell a stale ceiling from a fresh one there.
  - "The next request honours a lowered cap" is checked only for
    decisions that started after the `cap_set` write committed. A decision
    that read before the commit may report the old ceiling and is in
    spec. The trace has no start time, so ordering comes from the order
    in which the lap issues requests, not from the trace.
  - `authority` and `command` are what the emitter says it read. A relay
    that computes the right inputs and then decides with different ones
    is caught only where the verdict contradicts the inputs. The Verus
    proof of `decide`, not replay, covers the pure gate.
  - The receive-pack preflight (`authorize_git_access` at member, in
    `transport.rs` `receive_pack`) is untraced. A push it refuses ends
    before the pack is decoded or the hook runs, and emits no `decide`, so
    a fresh push after a cap is lowered shows only the client-visible
    refusal. The trace cannot see a preflight that refuses wrongly. A
    preflight that admits wrongly is caught only if that push goes on to
    reach the land's `decide`. The final recheck under the land's own
    snapshot is checked by the in-flight test, which lowers the cap after
    the hook succeeds and before the land.
  - Approvers' keys, reviewer counting and check evidence are not
    re-derived. The checker judges only whether the pusher's authority
    reaches the command's role.
  - The Verus gate (`buzz-git-gate` `may_act`/`credited`) has no writer
    role: given a writer key as `Role::None` with a grant, it would credit
    a writer agent of a reading owner that grant where the relay credits
    nothing. The relay never hands it that input today: every writer route
    credits the same `None` as the grantless route, so `routes` in
    `land.rs` drops them and the gate sees no grant. The land's legacy
    check also refuses the push with `not a channel member`, and the trace
    records the key as `writer`, so the checker fails an allow. The proof
    alone does not cover it. Follow-up after PR 3.

## What turning the harness off means

`Tracer = NoopTracer` (the production default) makes every emit and
guard arm a no-op call. The relay still runs and still decides
correctly because the gate is **observation only** — it does not feed
back into the decision. Turning it off only loses observability.

The CI command (below) constructs an in-memory tracer and asserts every
recorded trace against `check_trace`. If you bypass the CI command and
run with `NoopTracer`, you get no signal.

## CI command

The gate's bite is enforced by three test surfaces that MUST stay green
on every PR:

```sh
# 1. Schema + checker unit tests (9 tests). Cover the transition rules
#    directly — every `TraceAction` variant has a passing case and at
#    least one mutation-class bite case.
cargo test -p buzz-conformance --lib

# 2. Replay fixtures (5 tests). Three JSONL traces in
#    crates/buzz-conformance/tests/fixtures/ are committed for reviewer
#    visibility. The test reconstructs each from typed Rust, asserts
#    the committed file matches byte-for-byte (so a schema-change PR
#    must update the fixtures), then replays through `check_trace`:
#
#    - good.jsonl                       → Ok(())
#    - bad_host_channel_mismatch.jsonl  → IllegalTransition
#    - bad_coverage_breach.jsonl        → CoverageBreach
#
#    To intentionally refresh fixtures after a schema bump:
#    BUZZ_CONFORMANCE_UPDATE=1 cargo test -p buzz-conformance --test replay_fixtures
cargo test -p buzz-conformance --test replay_fixtures

# 3. EmitGuard coverage-breach self-test (2 tests in
#    crates/buzz-relay/src/conformance/mod.rs). Proves the Drop guard
#    records `ImplBug` when no emit reaches the tracer, and stays
#    silent when an emit did. The seam-name string flows through.
cargo test -p buzz-relay --lib conformance::

# Together: 9 + 5 + 2 = 16 tests; mutate-bite proven for the NI,
# IllegalTransition, and CoverageBreach gates. The integration replay
# (live relay → JsonlTracer → check_trace) lands with the read-seam
# patch onto Max's req.rs work.
```

The integration replay is the **next** ratchet — once the read-seam
emitter lands on Eva's integration branch the harness will drive the
existing e2e suite with a `JsonlTracer` per request and assert
`check_trace` for every captured trace.

### Desktop Git auth

Replay checks action-fact correspondence with the provider issuance and relay
acceptance in `MultiTenantAuth.spthy`. Replay independently compares the observed NIP-98 signer and FI subject.
It trusts the observed proof verification
results and the two emitters. It cannot verify cryptography, FI expiry arithmetic,
the member/grant decision, or isolation of the parent credential. CI raw-key
authorization needs separate evidence. A provider may issue a proof that never
reaches the relay. Every proof acceptance requires Desktop correlation. Repository authorization
runs later and its outcome is outside this record.
The independent ingress count detects omitted request pairs in an isolated lap.
A count cannot identify a missing request replaced by a spurious request.

## Git check evidence replay

The Git land checker compares admitted check statements, effective
requirements, decisions and committed receipts from an instrumented run.
For a captured admission, its fenced repo version identifies which
decisions must see it, independent of emitter order. The checker can
start from current runs read by a decision after tracing began, but it
cannot independently establish whether that projection is complete. A
missing current run is detectable only if another captured fact makes
the omission observable. Older runs stay in storage and are pruned
from the decision read, so a bounded snapshot does not bound growth of
the evidence log.

The land checker detects a repository version change between the decision
read and a successful pointer swap. The swap trace records the version at
the swap, and the receipt is emitted after commit. Neither gives replay a
reservation release observation ordered against evidence admission. An
admission emitted between the swap and receipt can therefore represent
either an admission during a faulty reservation or a legal admission after
release that emitted before the receipt. The `check-admission-unfenced`
TLC seed covers the reservation rule. Replay covers the observed version
and snapshot mismatches.

The checker takes effective requirements and the update's original inputs
from the deciding snapshot. It does not re-derive those requirements from
the policy documents or verify the signed event, Git graph, database
query, or SQL isolation. It checks conflicting terminal states observed
in admitted history. Refused attempts and event-id replays do not produce
an admission record. The guard covers armed append paths. Scenario
requirements cover the actions named by the scenario, and a missing
uncaptured append outside those paths can be invisible.

The receipt comparison depends on emitting the committed receipt's actual
check IDs. The relay projects them from the committed audit entry's
`counted` field, not from the decision it remembered. Multi-process replay
needs admission and decision traces collected into the same input to compare
them.


## Git commit signature replay

Land replay checks the conversion from per-ref object facts and the
recorded principal snapshot to gate inputs, credited approvals, and
receipt signer facts. The checker has no Git object graph, raw commit
bytes, signature envelope, or database connection. It can detect missing
verification for a reported commit, a signer mapped incorrectly into
the gate, and a gate that allows without the required signatures. The
Git walk, cryptographic verification, and recorded principal lookup
remain runtime obligations. Live laps exercise those boundaries,
including the distinction between a bad commit signature and a valid
commit signature with a bad owner attestation. Signer independence
covers relay-recorded ownership. An embedded owner attestation or a key
that someone controls without registering that ownership adds no edge.

The receipt comparison applies to the emitted receipt projection.
Durable audit storage requires its own read-back check. The land trace
also does not reconstruct the full reviewer eligibility and quorum
decision. It rejects a credited approval that violates signer
independence or lacks complete signature coverage.

# Git governance: checks and receipts

This describes what the relay judges when a governed Git change lands, and
what it records. [VISION_GOVERNANCE.md](../VISION_GOVERNANCE.md) is the
contract this is moving toward. The commit point itself is in
[git-on-object-storage.md](git-on-object-storage.md#axioms) (§Governed lands).

## Decision and proof scope

Verus verifies the push-policy evaluator, `buzz_git_gate::decide`, and its
evidence-credit predicates. Default-branch changes use the same land
transaction and receipt path. Their authorization uses the credited channel
admin check in `api/git/settings.rs`, outside that evaluator and its Verus
proof.

## Governance rollout preflight

Run these read-only `psql` queries on the primary or a current database
snapshot, once per community. Set `community_id` with
`\set community_id <community-uuid>`. The repository inventory works before
and after the additive repository-authority migration. Drain legacy Git
writers before serving writes from the upgraded relay. See the
[cutover and rollback constraints](git-on-object-storage.md#axioms) and the
[deletion executor rollout order](git-grants-rollback.md).

Installing the first floor adopts every ungoverned repository's pending
legacy pushes before the command commits, so in a community with many
repositories `buzz gov floor set` can outlast the CLI's 30 s request
timeout. Raise `BUZZ_TIMEOUT_SECS` for that command, and if it still times
out, check with `buzz gov floor get` before publishing again.

### Repository inventory

- **No usable channel binding.** The announcement has no valid first
  `buzz-channel` tag and no pin, or its effective channel is missing or
  deleted. Bind the repo to an active channel using the supported
  announcement or governance command before assigning push roles.
- **Missing active role.** Announcing a repo or owning the announcing agent
  no longer confers push authority. A push using only that authority is
  refused. Check who pushes today and give those keys the needed role in
  the pinned channel, or give an agent a stored push grant from an eligible
  owner. The inventory checks the announcer and any recorded owner for an
  active role. An active role alone can still be insufficient for a push.
- **Unsupported protection rule.** An unrecognized `buzz-protect` rule now
  refuses pushes to the repo, regardless of which ref matches the pattern.
  Correct the signed announcement or remove the obsolete rule after confirming
  the intended protection. The query lists unknown tokens and invalid `push:` roles
  on the latest global announcement the push hook reads. The binding
  inventory also includes channel-scoped announcements, as governance does.
- **Name ends in `.git`.** The new relay refuses such announcements and
  offers no Git URL for a stored name with that suffix. Plan a supported
  replacement name and verify that its refs and object history are available
  before draining the old writers.

```sql
WITH announcement_rows AS (
    SELECT community_id, pubkey, d_tag AS repo_id, tags, channel_id, created_at, id
    FROM events
    WHERE community_id = :'community_id'::uuid AND kind = 30617
      AND deleted_at IS NULL AND d_tag IS NOT NULL
), announcements AS (
    SELECT DISTINCT ON (pubkey, repo_id) community_id, pubkey, repo_id, tags
    FROM announcement_rows
    ORDER BY pubkey, repo_id, created_at DESC, id ASC
), push_announcements AS (
    SELECT DISTINCT ON (pubkey, repo_id) pubkey, repo_id, tags
    FROM announcement_rows
    WHERE channel_id IS NULL
    ORDER BY pubkey, repo_id, created_at DESC, id ASC
), bindings AS (
    SELECT a.community_id, a.pubkey, a.repo_id,
           COALESCE((to_jsonb(n)->>'channel_id')::uuid,
                    CASE WHEN pg_input_is_valid(tag.channel, 'uuid')
                         THEN tag.channel::uuid END) AS channel_id
    FROM announcements a
    LEFT JOIN git_repo_names n
      ON n.community_id = a.community_id AND n.repo_id = a.repo_id
     AND n.owner_pubkey = encode(a.pubkey, 'hex')
    LEFT JOIN LATERAL (
        SELECT regexp_replace(tag->>1, '^urn:uuid:', '') AS channel
        FROM jsonb_array_elements(a.tags) WITH ORDINALITY AS t(tag, position)
        WHERE tag->>0 = 'buzz-channel'
        ORDER BY position
        LIMIT 1
    ) tag ON true
), resolved AS (
    SELECT b.*, c.id AS live_channel_id
    FROM bindings b
    LEFT JOIN channels c ON c.community_id = b.community_id
      AND c.id = b.channel_id AND c.deleted_at IS NULL
)
SELECT 'no usable channel binding' AS finding, repo_id,
       encode(pubkey, 'hex') AS announcer, channel_id::text AS detail
FROM resolved
WHERE live_channel_id IS NULL
UNION ALL
SELECT 'missing active role', b.repo_id, encode(b.pubkey, 'hex'),
       key.kind || ' ' || encode(key.pubkey, 'hex') || ' in ' || b.live_channel_id
FROM resolved b
LEFT JOIN users u ON u.community_id = b.community_id AND u.pubkey = b.pubkey
CROSS JOIN LATERAL (VALUES ('announcer', b.pubkey),
                          ('recorded owner', u.agent_owner_pubkey)) AS key(kind, pubkey)
WHERE b.live_channel_id IS NOT NULL AND key.pubkey IS NOT NULL
  AND NOT EXISTS (
    SELECT 1 FROM channel_members m
    WHERE m.community_id = b.community_id AND m.channel_id = b.live_channel_id
      AND m.pubkey = key.pubkey AND m.removed_at IS NULL
  )
UNION ALL
SELECT 'unsupported protection rule', a.repo_id, encode(a.pubkey, 'hex'), rule.value
FROM push_announcements a
CROSS JOIN LATERAL jsonb_array_elements(a.tags) AS t(tag)
CROSS JOIN LATERAL jsonb_array_elements_text(t.tag) WITH ORDINALITY AS rule(value, position)
WHERE t.tag->>0 = 'buzz-protect' AND rule.position > 2
  AND rule.value NOT IN ('no-force-push', 'no-delete', 'require-patch',
                         'push:member', 'push:admin', 'push:owner')
UNION ALL
SELECT 'name ends in .git', repo_id, owner_pubkey, NULL
FROM git_repo_names
WHERE community_id = :'community_id'::uuid AND right(repo_id, 4) = '.git'
ORDER BY repo_id, finding, detail;
```

### Open changes under NIP-FI enforce

For communities already in enforce mode or about to switch, run this query
for each open change subject that needs human review. Set `repo` to
`30617:<announcer-hex>:<name>`, `target_ref` to the full destination ref,
and `head_oid` to the candidate commit. The query flags the latest
positive approval per signer and subject whose recorded issuer is missing
or differs from `person`. It keeps the observed base in the output so an
operator can compare it with the current target for rules requiring a fresh
base. It inventories stored evidence only. An empty result can also mean
there is no recorded approval. Have eligible reviewers submit fresh signed
approvals under enforce and confirm they meet the current repo rules.
A replay keeps its previous issuer classification.

```sql
WITH latest AS (
    SELECT DISTINCT ON (actor_pubkey, detail->'evidence'->>'base')
           seq, actor_pubkey, detail->>'issuer' AS issuer,
           detail->'evidence'->>'base' AS observed_base,
           detail->'evidence'->'body'->'approved' AS approved
    FROM audit_log
    WHERE community_id = :'community_id'::uuid AND action = 'git_evidence'
      AND detail->'evidence'->>'repo' = :'repo'
      AND detail->'evidence'->>'git_ref' = :'target_ref'
      AND detail->'evidence'->>'head' = :'head_oid'
      AND detail->'evidence'->'body'->>'type' = 'approval'
    ORDER BY actor_pubkey, detail->'evidence'->>'base', seq DESC
)
SELECT seq, encode(actor_pubkey, 'hex') AS reviewer, observed_base, issuer
FROM latest
WHERE approved = 'true'::jsonb AND issuer IS DISTINCT FROM 'person'
ORDER BY seq;
```

## Check scope

**A check that passed on a commit counts for that commit on any ref and any
base in the same repository, while the pass remains the latest applicable
result from a trusted producer.**

A trusted check producer signs a kind:9061 evidence event whose subject
names the community, repository, ref, head commit and base commit
(`crates/buzz-core/src/governance/evidence.rs`). The relay verifies and stores the
whole subject. At the land, though, it reads evidence by repository and head
only (`git_evidence::read_in_transaction`), and a check result reaches the
decision as name, reporter, head, result and sequence (`api/git/gate.rs`,
`EvidenceBody::Check`). A check rule is met by the newest result from a
producer trusted for that check name, on the change's new commit, if that
result passed. The policy model states the same thing (`TrustedPosts` and
`CheckPasses` in `docs/spec/GitGovernance.tla`), and so does the verified
evaluator (`trusted_result` in `crates/buzz-git-gate/src/lib.rs`).

The ref and base are carried in the signed subject but not judged.
Consequences:

- A pass reported while the commit was on a feature branch also satisfies a
  check rule when the same commit lands on `main`.
- A pass computed against an old base still counts after the target moves.
  A fresh-target rule binds approvals to the current tip, not check results.
- There is no pending state. A missing result, or a newest result that
  failed, blocks the change. Nothing distinguishes "still running" from
  "never ran".

That is sound for checks whose outcome depends only on the commit's tree
(lint, unit tests, a secret scan of the commit). Do not rely on a check that
depends on the target branch, its base or the merge result (integration
against `main`, a merge-queue build) until check rules can name a target and
base scope and the decision judges them. The vision requires that scope.

## Receipts

Every record is an entry in the community's hash-chained audit log
(`crates/buzz-audit`). `buzz-admin audit-verify` checks the chain.

| Action | Written when |
|---|---|
| `git_landed` | A land committed a push or default-branch change, in the same transaction as the change. |
| `git_refused` | A land refused the change in its transaction, or a pre-land check refused the push. A pre-storage secret-scan refusal has `stage: "scan"`. The scan and pre-receive hook record refusals on a best effort basis. |
| `git_read` | A governed read was authorized and recorded before delivery, as below. |
| `git_evidence` | Evidence (kind:9061) was admitted. |
| `governance_changed` | A governance document changed. |
| `git_grant_changed` | A stored grant was issued or revoked. |

A land receipt names the manifest and its parent, the ref updates, the actor
and whom it acts for, the credited role, the policy heads in force, the
evidence and checks counted, and the reasons for a refusal. A land whose
receipt cannot be written does not commit.

A land refused because its NIP-FI assertion expired gives the reason
`nip_fi_expired`. In enforce mode the assertion's expiry joins the grant's
as a deadline checked when the change is written, so a change admitted
just before its assertion lapsed is refused, nothing moves, and the client
gets the same `403 evidence rejected` the door gives an expired assertion.
A change that also lost to a concurrent writer or outlived its grant is
`superseded`, as outside NIP-FI.

In enforce mode an approval counts toward a review only if the assertion
that admitted it identified its signer as a person: a `nip-fi+jwt` token,
or an `at+jwt` for a resource owner. An agent assertion, an OAuth client
subject, and an approval admitted in off or shadow mode, or before the
switch to enforce, never fill a human slot.
Evidence keeps the class first recorded, so a replay cannot change it. An
approval still counts after its assertion lapses. Off and shadow judge
approvals as before. Open changes need fresh human approvals after a
community switches to enforce.

Nobody who brought a commit to the repository may approve its promotion,
and who brought it is read from `git_landed` push receipts. Attribution
starts with the first push the relay recorded. A repository whose history
predates the upgrade, or was imported, has no receipts for those commits,
so their committers are not excluded. Until that history is attributed,
pick reviewers for it who did not write it. Keep a repository's receipts
when restoring or migrating it. An alias at an existing tip brings no
commits. If the last ref reaching a commit was deleted, a later push that
makes it reachable again records its pusher. Older receipts can attribute
an alias creator and still exclude that reviewer. They are kept as written.
When a push makes more than 10,000 commits newly reachable, its receipt
omits `brought`. Later reviews in that repository exclude the pusher and
its owners for every commit, including commits on other refs.

### Which reads produce `git_read`

A `git_read` entry proves an authorized read attempt, not delivery. The read
is decided and recorded in one transaction before anything is shown, and a
read whose record cannot be written is not served (`api/git/reads.rs`). Its
`door` is:

- `fetch`: Git smart HTTP `info/refs` (for both `git-upload-pack` and
  `git-receive-pack`) and `git-upload-pack`. The entry names the manifest
  shown.
- `state`: the default-branch `GET`, and the bridge's repository-scoped
  governance queries: `git_effective`, `git_grants`, `git_receipts`, and
  `governance_head` for a repository document (rules, labels or bind).

These reads produce no `git_read` entry:

- Any read of a repository that is not governed. Governance only grows, so a
  repository found ungoverned was ungoverned when the read was decided.
- A refused read. It shows nothing and records nothing.
- `governance_head` for a community document (the floor or the trusted
  checks). It is authorized by community membership, not by a repository.
- NIP-34 events and repository discussion read through REQ, COUNT, search
  or live delivery. For a private repository binding, the relay checks current
  channel membership and any channel restriction on the reader's credential.
  These reads produce no `git_read` receipt. The caveats are in
  [VISION_GOVERNANCE.md](../VISION_GOVERNANCE.md#honest-edges).

Other logging may also see these reads. The audit log is the record this
document describes.

### Discussion scope and rollout

The event store records the resolved coordinate or confirms that an event has
no repository scope. An unstamped row goes through the same classifier on read.
This covers events written by an older relay during a rolling upgrade and
allows a reply to become visible in history once its root arrives. The relay
withholds an event while it cannot confirm the scope. Deploy the new readers
everywhere before relying on private discussion in a mixed-version community.
Rolling back a reader reopens the same gap. Older readers do not check
repository access for notes, deletions, reactions or NIP-22 comments
(kinds 1, 5, 7 and 1111).

The relay checks up to 128 distinct events, including the event being classified.
A shared ancestor counts once. A stamped ancestor counts as one event and
ends that branch of the walk. Its stored scope survives erasure of earlier
events. An erased, unstamped ancestor of a kind that can carry repository
scope leaves the result unresolved. Missing parents, cycles, and ancestry beyond the
budget leave scope unresolved, even when the event has a repository tag of its own.

## What the proofs cover

The Git decision has machine-checked results, each bounded as stated here.
Passing them says nothing outside these limits.

**Verus proves the evaluator, not its input.** `buzz_git_gate::decide` is
proved to allow a push exactly when `lands_ok` holds for the `Input` it is
given (`crates/buzz-git-gate/src/lib.rs`), and `lands_ok` restates
`LandsUnderCurrentAuthority` from `docs/spec/GitGovernance.tla`. Cargo builds
the same function bodies that Verus checks. The relay builds the `Input` in
`api/git/gate.rs` and `buzz-db`'s `git_land`, outside the proof. That covers
SQL authorization and admission, owner resolution, live grants, the
floor's grant ceiling for the repo's labels (`KeyFacts::ceiling`), evidence
selection and the newest approval per signer, ref, head and base, NIP-FI
classification, rule expansion, Git ancestry and fast-forward detection, the
secret scan, and commit attribution (`introducers`). A fact the `Input` has
no field for cannot change the verdict. A fact it carries wrongly is not
caught by the proof. `KeyFacts::who` holds one `Owner`, so the input
describes at most one level of ownership. The TLA+ model's `TypeOK` makes
the same assumption (every owner is a person). The adapter meets it: before
`decide`, the relay resolves the pusher's controlling person through at most
16 ownership edges and refuses a cycle or a longer chain, so Verus takes the
resolved principal as input. Review attribution and new receipts use that
controller; the agent's grant and channel role still come from its immediate
owner. Historical attribution follows both the actor and the stored `for`
through current ownership, and stops on a cycle.

**The refinement is bounded.** TLC checks that the row protocol refines
`GitGovernance.tla` and `GitRefDB.tla` (`MCGitGovernanceLand.tla`) for one
repository with one branch, an admin, an owner and two agents pushing under
grants that share one expiry, with the owner's ban as the only authority
write. `MCGitGovernance.tla` checks the policy over its own small casts. The
results are exhaustive for those instances only. They don't cover every
combination of rules, the parsers, or the resource limits (document size,
evidence and grant list limits, `MAX_BROUGHT`).

**The cache is modeled apart from the row.** `GitGovernanceLand.tla` has
one pointer, the row, and `GitPushPath.qnt` starts from a stamped manifest.
`GitCache.qnt` adds the object-store cache beside the row: the empty seed
written at announcement and the rule that only that exact seed trails,
lost cache writes, the push's load and the read, legacy pushes and their
adoption, and deletion's freeze. Its bounds
are two pushers, two legacy pushes and eight manifests. No chain within them
reaches `CHAIN_HOPS`, so `fixedNearBound` and the bound's fault modules set
the bound to 2: a write that finds the cache at the bound advances it, and
`pastBoundOnly` shows that without the advance, lost cache writes strand the
repository. Random simulation does not reach a seed or absent cache at the
bound, which needs three lost cache writes and a late seed write in a row;
`a_late_seed_cache_write_cannot_strand_the_repository` and
`a_late_create_only_cache_write_cannot_strand_the_repository` cover it.
Turning governance on adopts a pending legacy chain first, and refuses if
that check fails. Its one
assumption is that no legacy relay pushes while governance is being turned
on; a push in that window gets 409 until an operator reconciles it.

In `GitPushPath.qnt`, a COMMIT that returns an error has an unknown outcome,
not a failure: it may have committed with its acknowledgement lost. The
relay answers 503 for that error alone (`land.rs`, `outcome_unknown`):
"outcome unknown: the change may have landed; fetch to check" when the
transaction would have landed the change, and "the change did not land; its
receipt may have been recorded" when it would have refused it. A lost
acknowledgement can't be produced in a test, so a unit test pins the source
instead.

**Discussion audience is modeled apart from `GitGovernance`.**
`GitGovernance` still starts from a resolved repository and covers Git reads
and changes. `GitDiscussionAudience.tla` (`MCGitDiscussionAudience.tla`,
checked in `docs/spec/check.sh`) models NIP-34 and discussion visibility
separately: three-state coordinate stamps (`Resolved`, `Unresolved`,
`NotRepo`), rolling-upgrade legacy writes (`Unresolved` on disk, resolved on
read), open-to-private channel flips, live-subscription eviction and
re-admission, credential channel scope, missing-channel bindings, and Git-only
grants across `live`, `req`, `search`, and `count`. An unbound NIP-34
repository (`bind[r] = None`) is explicitly community-public (matching
`git_visibility.rs::push_bindings`), whereas a bound repository whose channel
is missing or deleted (`bind[r] = Missing`) fails closed. TLC checks five
properties restated directly from ground truth (`SpecAudience` and `TrueCoord`,
never calling the relay evaluator): `NeverDeliversUnresolved`,
`DeliversOnlyToAudience`, `NothingAfterEvict`, `GitGrantGivesNoAudience`, and
`ReplyWaitsForRoot` over its small bounded casts (two channels, two
repositories, four events, up to four readers), plus nine seeded faults and
two reachability checks (`NeverDelivers` for resolved replies and
`NeverDeliversUnbound` as the unbound-repo positive control). `NothingAfterEvict` and
`GitGrantGivesNoAudience` are structural corollaries of
`DeliversOnlyToAudience`, so `skip-evict-on-live` and `grant-is-audience`
violate both their named property and `DeliversOnlyToAudience`; similarly
`orphan-uses-own-a-tag` and `read-uses-own-a-tag` violate both unresolved
withholding and current-audience delivery (their `*-others` checks prove the
remaining orthogonal properties still hold). The model stops at one parent hop
and leaves SQL ancestry traversal, the 128-distinct-node recursive-`UNION` walk
cap, multi-owner `30618` ref-state bindings (including discussion that
addresses a `30618`, which is stamped by registry name as `30618:<d>`), and
production query plumbing to `buzz-db`'s `git_visibility` and trace replay.

**Conformance replay checks traces that ran.** `buzz_conformance::git_land`
replays the land's trace against an independent checker, only in runs with a
tracer armed (tests; production uses `NoopLandTracer`). Five limits apply:

- It compares the repository's `authority_version`. Community, membership
  and admission writes are fenced by other locks, which the trace doesn't
  record.
- `Receipt` steps are rebuilt from the decision the land remembered
  (`land.rs`, `Trace::receipts`), not decoded from the stored audit entry. A
  receipt stored with the wrong content would still pass.
- The relay emits no `PointerObserved`. Only fixtures do, so replay never
  checks that the stored pointer moved only by a won land.
- Delegation caps (trace v2) are checked from the inputs each `Decide` and
  `Read` reports: own role, owner role, grant level and ceiling, plus the
  command's needed role. A stale ceiling is caught only after a `CapSet`
  witness, which laps and tests record and production writers do not. It
  is caught only for decisions that started after that write committed,
  because a floor write bumps no repository's `authority_version`.
- The receive-pack preflight, a member check before the pack is decoded,
  emits no `Decide`. A fresh push it refuses leaves no trace, and the trace
  can't see a preflight that refuses wrongly. The final land decision,
  under its own snapshot, is traced. A test that lowers a cap mid-push
  replays it.

Desktop Git auth replay joins the scoped provider’s issuance to each enforce-mode
proof acceptance by public NIP-98 event ID. The repository authorization door
can subsequently refuse the authenticated request. The checker compares the routed repo and
service with the stored handle scope and balances relay decisions against an
independent ingress count. It also compares the observed FI subject with the
NIP-98 signer. The proof checks are observations from the verifier.
Cryptography and CI authorization remain outside this replay. See the
[trace schema](../crates/buzz-conformance/TRACE_SCHEMA.md) and
[limits](../crates/buzz-conformance/LIMITS.md).

`buzz_conformance::discussion` replays discussion audience against the
five properties of `GitDiscussionAudience.tla`. The relay emits each ingest
stamp, each delivery candidate on every path (live, history, search, count),
each eviction at membership revocation, and the membership, binding and grant
writes. The checker rebuilds audience from those writes and never trusts the
inputs a delivery reports. Five limits apply (full list in
`crates/buzz-conformance/LIMITS.md`):

- It derives a reply's repository from its root's stamp and parses no tags.
  A root's own stamp is taken as written.
- A membership, binding or grant write that emits no fact is invisible to
  it, and so is credential scope (`in_scope`).
- Withholding is always allowed. Over-withholding is caught by the laps,
  not by the replay.
- Traced reads run a different query. History and COUNT skip recent-pass
  splitting and the per-channel lateral, and page in a CTE. Those shapes are
  covered by the untraced laps and the existing unit tests, not by replay.
- History traces all delivered rows and up to 1,024 withheld rows. COUNT
  traces up to 1,024 rows in total, even when every row is visible. Replay
  reports a coverage breach when the trace omits a candidate.

**Limits the decision keeps on purpose.** Each one fails closed or is
documented as unsupported:

- A trusted check counts for its commit on any ref and base
  ([Check scope](#check-scope)). Target-sensitive checks are unsupported.
- Imported history and history from before the upgrade have no receipts, so
  their committers are not excluded from review
  ([Receipts](#receipts)). Reviewer checks walk the commits gained by each
  updated ref. If these walks exceed the shared limit of 10,000 entries,
  all prior pushers are excluded from review.
- Code-owner and reviewer-group requirements have no input yet. The adapter
  maps them to `Unknown`, which denies.

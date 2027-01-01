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

**A check rule is met by the current run of its trusted producers on exactly
the subject its context names. Version 2 orders runs by signed run number.**

A trusted producer signs a kind:9061 `check_run` (evidence version 2,
`crates/buzz-core/src/governance/evidence.rs`, [NIP-GG](nips/NIP-GG.md)).
Its `context` decides which subject fields the land judges. Every other field
is signed provenance:

| Context | Judged | Provenance |
|---------|--------|------------|
| `commit` | head | ref, base |
| `target` | head, ref, base | |
| `merge` | merge OID, ref, base | head |

A rule names a check and its context, and may pin one trusted `producer`.
The producer set is the trusted document's keys for that check, cut to the
pin when there is one. An empty set, or a pin that the trusted document
doesn't name, is unmet. Within a set, each producer's current run is its
highest signed run on that subject. A stored version 1 check row reads as a
`commit` run older than any signed run, ordered by audit sequence. A run
passed when it has a passed row and no failed one. The rule is met when some
producer's current run passed and no producer's current run is pending or
failed. A pinned rule ignores every other key, so another key can neither
satisfy it nor veto it.

Admission (`git_evidence::prepare`) keeps each run honest. A re-signed
duplicate, or a late `pending` for a finished run, is a no-op that appends
nothing. A terminal status that contradicts the recorded one is refused. A
lower run is stored as history, and the land never reads it: per producer
and subject, the land reads only the current run's rows
(`git_evidence::read_in_transaction`). The policy model
(`CheckProducers`, `CurrentCheckRows` and `CheckPasses` in
`docs/spec/GitGovernance.tla`) and the verified evaluator (`check_met` in
`crates/buzz-git-gate/src/lib.rs`) state the same rule.

A decision credits each passed row of a passing current run whose producer
is in a rule's set. A veto from another producer denies the rule but keeps
that credit, as with approvals when the review count is short. A rule without a
context is a `commit` rule, so existing documents keep their meaning.

### Upgrading check producers

This release accepts both version 1 and version 2 checks. Keep every
producer on version 1 and keep existing rule syntax until every relay
serving the community runs this release and old instances have drained.
Lands can continue, but relays can disagree when several keys are trusted
for one check. If A fails and B then passes, an older relay counts only B.
This release blocks land until A passes or the policy changes.

An older relay ignores version 2 runs and could land
on a stale version 1 pass despite a newer pending or failed check.

Then switch producers to version 2 and enable the new rule fields as
needed. Switch all runners sharing a signing key together and keep them
on version 2. A later version 1 failure gets `OK true` but cannot supersede
a version 2 pass. This release is the oldest safe
rollback target after the switch. Verify that a pending run blocks land
and that its matching pass allows it. Move all producers before the
follow-up release, which will refuse version 1 checks. Approvals stay on
version 1.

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
A signer is the author of what it signed. Each ref's entry in `counted`
names the keys whose NIP-GS signature verified on a commit the ref gained,
as `signers`, and an approval by one of them, or by an owner the relay has
recorded above one, does not count for that ref. An owner attestation in a
signature names nobody here. When the relay could not list or read every
gained commit, the entry says `signatures_complete: false` and no approval
counts for that ref. A push of unsigned commits whose read was complete has
the receipt it had before signatures were read.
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
- Raw NIP-34 events (repository announcements, kind:30618 ref state,
  patches, pull requests, issues and statuses) read through REQ, COUNT,
  search or live delivery. They are ordinary relay events, not a governed
  read door. For a private repository binding, the relay checks current
  channel membership and any channel restriction on the reader's
  credential. These reads produce no `git_read` receipt. The caveats are in
  [VISION_GOVERNANCE.md](../VISION_GOVERNANCE.md#honest-edges).

Other logging may also see these reads. The audit log is the record this
document describes.

### NIP-34 ancestry limit

The relay follows at most 16 links to resolve the audience of a NIP-34
event. A linear series can contain 17 patches, including the patch being
read. From the eighteenth patch onward, its unresolved ancestor withholds
the patch from every reader, including the author and channel members.
This applies even if the patch has its own repository tag.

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
secret scan, commit attribution (`introducers`), commit signature
verification and its object cache (`signers`), and signer ownership
(`owner_edges`). A fact the `Input` has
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

**Metadata resolution is outside the models.** `GitGovernance` starts from a
resolved repository. Raw NIP-34 reads resolve the repository from the event
in SQL (`buzz-db`'s `git_visibility`) and write no `git_read`. No model
covers that resolution, so none of them establishes confidentiality for
patch chains or for ref-state notices.

**Conformance replay checks traces that ran.** `buzz_conformance::git_land`
replays the land's trace against an independent checker, only in runs with a
tracer armed (tests use an observing tracer and production uses
`NoopLandTracer`). It checks that each ref's gained commits have a
verification outcome, no verified signer principal receives approval
credit for that ref, and a ref that requires signed commits allows only
with complete, verified signatures. It also checks signer labels and
completeness in the receipt. Six limits apply:

- The checker trusts the reported Git walk, object verification and
  recorded principal snapshot. It compares those inputs with what the
  gate used, without opening Git objects, reading owner attestations or
  looking up owners itself.
- It compares the repository's `authority_version`. Community, membership
  and admission writes are fenced by other locks, which the trace doesn't
  record.
- `Receipt` steps are projected from the committed audit entry's
  `counted` field (`land.rs`, `Trace::receipts`). Check admissions are
  traced after their commit, and a check row committed without its
  `EvidenceAdmitted` step traces as a `git_check_admission` coverage breach.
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

**Limits the decision keeps on purpose.** Each one fails closed or is
documented as unsupported:

- A `commit` check counts for its commit on any ref and base. Rules that
  need the target or the merge result must say so
  ([Check scope](#check-scope)).
- Check history is not capped per check. A land reads at most the current
  run's rows per producer and subject. Each signer has at most 256 distinct
  evidence subjects per judged commit (the merge in `merge` context), and
  can always update a subject it already has.
- Imported history and history from before the upgrade have no receipts, so
  their committers are not excluded from review
  ([Receipts](#receipts)). Reviewer checks walk the commits gained by each
  updated ref. The walk budget is 10,000 commit entries per ref and
  50,000 across a push's per-ref walks. Each ref gets the smaller of its
  own limit and the push budget remaining when it is processed. A walk
  that exceeds its allowance is incomplete and consumes that allowance.
  Later refs that gain commits are incomplete if the remaining budget
  cannot cover them. Once the push budget is spent, each later ref that
  may gain commits is incomplete without a walk, and a deletion stays
  known to gain nothing. Earlier completed walks retain their coverage.
  A commit object larger than 1 MiB is not verified. The relay records it
  as unreadable and marks its ref incomplete.
  An incomplete walk or unreadable object withholds independent approval
  credit for that ref and denies when signed commits are required. A newly
  created ref brings its whole reachable history into scope. A large
  history can exhaust the budget even under an ordinary review rule, and
  unsigned legacy history can prevent creation under a signed-commits rule.
- Signed commits require an intact NIP-GS commit signature from any key.
  The relay caches who signed a commit, per community and object id, and
  never caches an unreadable one. Who that key is, and whether its
  approval counts, is read at each decision.
  Signer admission follows the repository's separate access rules.
  Signer independence follows relay-recorded ownership and leaves
  ownership that the relay never recorded outside that check.
- Code-owner and reviewer-group requirements have no input yet. The adapter
  maps them to `Unknown`, which denies.

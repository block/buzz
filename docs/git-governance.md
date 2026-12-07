# Git governance: checks and receipts

This describes what the relay judges when a governed Git change lands, and
what it records. [VISION_GOVERNANCE.md](../VISION_GOVERNANCE.md) is the
contract this is moving toward. The commit point itself is in
[git-on-object-storage.md](git-on-object-storage.md#axioms) (§Governed lands).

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
| `git_refused` | A land refused the change (same transaction, nothing moved), or the pre-receive hook refused it before any land ran. The hook's receipt is best effort: the push is refused whether or not it commits. |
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
when restoring or migrating it.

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

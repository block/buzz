---------------------------- MODULE GitGovernance ----------------------------
(***************************************************************************)
(* Who may change a governed Git repository, what proof a change needs,    *)
(* who may see it, and what record it leaves.  VISION_GOVERNANCE.md states *)
(* the contract in prose; this module states it precisely enough to check. *)
(*                                                                         *)
(*   community admins ──► floor, protected labels, trusted checks          *)
(*   repo admins      ──► repo rules, channel roles, binding, HEAD         *)
(*   owners           ──► agent grants, stored and revocable               *)
(*   anyone           ──► pushes, approvals, check results, reads          *)
(*                              │                                          *)
(*                              ▼                                          *)
(*     Accept(p): one step judges a push against the authority in force    *)
(*     at that step, and refuses it with a receipt or reserves it          *)
(*     Publish(x): a later step moves all its refs and writes its receipt  *)
(*                                                                         *)
(* GitRefDB.tla says a push is applied only if it is authorized.  This     *)
(* module says what "authorized" means, and that it is judged when the    *)
(* push is accepted, never when it was received: a role, grant, rule or    *)
(* approval that is gone by then does not count.  Between acceptance and   *)
(* publication no authority write to the repo is applied.  Time passes, so *)
(* a grant can expire while a push it allowed publishes, and check results *)
(* can arrive; the receipt keeps the evidence counted at acceptance.       *)
(* MCGitGovernanceLand.tla checks that the relay's commit protocol is a    *)
(* refinement of this module.                                              *)
(*                                                                         *)
(* The module has two halves.  The first is the relay's evaluator, written *)
(* the way the relay computes it: the role it credits each key with, the   *)
(* effective rules, counted approvals, the latest trusted check.  The      *)
(* properties at the end restate each promise directly, without the       *)
(* evaluator's structure.  Faults switches on one evaluator defect at a    *)
(* time; docs/spec/check.sh requires each to violate the property named    *)
(* for it, so every property is shown to constrain what it talks about.   *)
(*                                                                         *)
(* Decisions this module makes, so they can be argued with:                *)
(*   - Authority comes only from the repo's bound channel, for every key.  *)
(*     Announcing a repo, owning the agent that announced it, or being     *)
(*     named in its event grants nothing.                                  *)
(*   - A key acts with its own role in the channel, agents included.  An  *)
(*     agent with a recorded owner may also act under a live grant from    *)
(*     that owner, at the lesser of the grant's level and the owner's      *)
(*     role, and takes the higher of the two routes.  A grant never        *)
(*     narrows, and it reaches the repo, not the channel.  The floor may   *)
(*     cap delegated authority per label: the cap bounds the grant route   *)
(*     only, when a grant is issued and on every use, so lowering it cuts  *)
(*     existing grants at once; an agent's own role is never capped.  A    *)
(*     wildcard grant is admitted whatever the caps and capped per repo at *)
(*     use.                                                                *)
(*     An owner ban                                                        *)
(*     ends both routes.  The agent's work is its owner's work.            *)
(*     Stored grants cover one repo or every repo in the community. The    *)
(*     issuer or a direct admin of the grant's scope may revoke it.        *)
(*   - A push lands whole or not at all, and its commits stay in           *)
(*     quarantine, visible to no one, until it lands.  A repo has at most  *)
(*     one accepted push waiting to publish.                               *)
(*   - An approval names a repo, a ref, an exact commit, and the tip of    *)
(*     the ref when it was given.  Whether a later move of that tip makes  *)
(*     it stale is the rule's choice ("fresh-target"), not a universal one. *)
(*   - Approvals are counted at the decision, by reviewers who may act     *)
(*     then; one removed after approving no longer counts.                 *)
(*   - Code owners come from the ref being changed, so a change cannot     *)
(*     name its own reviewers, and owning code grants no access.           *)
(*   - A requirement the relay does not know denies.  There are no review  *)
(*     groups here: a group rule is such a requirement.  This module       *)
(*     accepts code-owner rules in documents, the looser side, so its      *)
(*     code-owner checks are the design target (see the rules below).      *)
(*   - Assumed, not enforced: an agent's recorded owner is a person        *)
(*     (TypeOK).  The relay does not refuse an owner that is itself an     *)
(*     owned agent, and its ban cascade reads ownership one level deep,    *)
(*     at Git and elsewhere (the Git gate reaches a second level only when *)
(*     the agent presents its owner's attestation), so a chain of owners   *)
(*     is outside this module.                                             *)
(*   - Archiving a repo's channel freezes its refs: no push lands.  Roles  *)
(*     survive, so reads and governance go on, and a rebind out of the     *)
(*     channel is how the repo is unfrozen.                                *)
(*   - A governance document changes only by a command that names the      *)
(*     document and the version it replaces, signed by a key that holds    *)
(*     the authority when the command is applied; so a captured command    *)
(*     cannot be replayed, here or onto another document.                  *)
(*   - Every decision, every read and every governance change is in the    *)
(*     record, and nothing leaves the record, not even when the channel    *)
(*     is archived.                                                        *)
(*                                                                         *)
(*   - "Own work" is every key that brought a commit to the repo (a        *)
(*     commit no ref in force reached when it landed; pointing a ref at a  *)
(*     commit another ref carries brings nothing) and every key whose      *)
(*     NIP-GS signature on a commit the change brings verifies.  Only a    *)
(*     verified signature names a signer: a commit signed badly, or in     *)
(*     someone else's name, is unsigned, so forging a reviewer's name      *)
(*     cannot disqualify the reviewer.  A signed-commits rule needs every  *)
(*     commit the change brings to the ref, not only those new to the      *)
(*     repo, to carry one.  Who signed a commit is a fact about the        *)
(*     commit (SignedBy); whose work that is, is judged at the decision.   *)
(*                                                                         *)
(* Not modeled: ref patterns (rules name refs), and secrets found after a  *)
(* push landed (removing them is an operator purge).                       *)
(*                                                                         *)
(* Where the relay is narrower or the module is broader:                   *)
(*   - Init sets brought = pushed: every commit's introducer is known.     *)
(*     The relay knows only pushes it recorded, so history from before     *)
(*     the upgrade, or imported, has no introducer to exclude.             *)
(*   - Every read is recorded here.  The relay records reads only of a     *)
(*     governed repo; an ungoverned one has nothing to prove.              *)
(*   - The "evidence" door is the design target.  The relay's doors are    *)
(*     fetch and state; signed evidence (kind:9061) is private audit data  *)
(*     with no read door yet.                                              *)
(*   - Nothing here admits or unbans.  Adding authority cannot make an     *)
(*     accepted push illegal, so the relay does not fence it.              *)
(*   - Closing a community withdraws Git authority that depended on open   *)
(*     admission; the relay serializes the close with those decisions, as  *)
(*     it fences Ban.                                                      *)
(*   - No walk here has a budget.  The relay records no brought list for a *)
(*     push whose repo-new walk is over budget, and later gate lookups     *)
(*     treat that pusher as an introducer of every commit.  Past the       *)
(*     per-ref budget a ref's signatures are Incomplete, so no approval    *)
(*     counts for it (Verus `reviews`).                                    *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
    People,        \* keys without an owner attestation (NIP-OA)
    Agents,        \* keys that carry one
    Channels,      \* channels a repo can be bound to
    Repos,         \* repositories
    RepoKey,       \* RepoKey[r]: the key that announced repo r
    Branches, Tags,
    Commits,       \* commits; Parent gives the history
    Parent,        \* Parent[c]: c's parent, or NoCommit
    Secret,        \* commits whose content the door's scanner detects
    CodeOwners,    \* CodeOwners[c]: keys the code-owner file at c names ({} at NoCommit)
    SignedBy,      \* SignedBy[c]: the key whose NIP-GS signature on c verifies, or None
    CheckNames,    \* names of checks
    Labels,        \* protected label values
    Content,       \* Content[b]: what the governance body named b says
    NoCommit, None,
    \* The instance: its starting state and the choices each actor has.
    Init_,         \* starting values
    GovChoices,    \* <<key, document, body>>: commands a key may sign
    RoleChanges,   \* <<channel, key, role>> a channel admin may apply
    Bans,          \* <<admin, key>>
    Registrations, \* <<agent, person>>: attestations an agent may present
    GrantChoices,  \* <<agent, repo or "*", level>> an owner may grant
    Proposals,     \* <<key, repo, {<<ref, new commit>>, ...}>>: pushes
    Reviews,       \* <<key, repo, ref, commit, owner>>: approvals; owner is the
                   \* person an attestation on the approval names, or None;
                   \* a sixth component is a base the approval names (Approve)
    Posts,         \* signed check statements, before the audit sequence is assigned
    ReadChoices,   \* <<key, repo, door>>
    TagChoices,    \* <<key, repo, labels body>>: channel topic edits
    Archives,      \* repos whose channel may be archived
    Attested,      \* the community enforces NIP-FI: every approval arrives
                   \* under an assertion stating its signer's class
    Faults         \* seeded evaluator defects; {} is the design

Keys == People \cup Agents
Refs == Branches \cup Tags
CommitOrNone == Commits \cup {NoCommit}

RECURSIVE Ancestry(_)
Ancestry(c) == IF c = NoCommit THEN {} ELSE {c} \cup Ancestry(Parent[c])

\* The ranked levels: a grant, a ceiling, or what a channel role credits.
Levels == {"none", "guest", "member", "admin"}
\* A "writer" may post in a channel but not read it.  It has no rank: as a
\* key it is credited nothing whatever its grant, and as an owner it caps a
\* grant to nothing.
ChanRoles == Levels \cup {"writer"}
Rank == [none |-> 0, guest |-> 1, member |-> 2, admin |-> 3]
\* The level a channel role credits on its own.
Level(x) == IF x = "writer" THEN "none" ELSE x
MinRole(a, b) == IF Rank[a] <= Rank[b] THEN a ELSE b
MaxRole(a, b) == IF Rank[a] >= Rank[b] THEN a ELSE b

(***************************************************************************)
(* Governance documents.  Each is one relay-signed state, replaced whole   *)
(* by an admin command:                                                    *)
(*   <<"floor", None>>    rules for every repo, or for repos with a label  *)
(*   <<"trusted", None>>  <<check, key>>: who may report each check        *)
(*   <<"labels", r>>      protected labels of repo r                       *)
(*   <<"rules", r>>       rules repo r's admins add                        *)
(*   <<"bind", r>>        the channel whose roles are r's permissions      *)
(*   <<"head", r>>        r's default branch; the relay changes it by a    *)
(*                        land, not a document                             *)
(* A ceiling is a floor entry with req "grant-cap", ref None, a label as  *)
(* scope, and check naming the highest role a grant may credit in a repo  *)
(* with that label; it is not a rule, so no ref is governed by it.        *)
(* A rule is [req, ref, scope, n, check]: scope is "all", a label, or     *)
(* "repo"; req is "admin-push", "no-force", "no-delete", "review" (n       *)
(* approvals), "fresh-target", "check" (the check named), "codeowners",    *)
(* "signed-commits", or                                                    *)
(* any other value, which stands for a requirement this relay does not     *)
(* know, an old "require-patch" included.  The relay does not resolve      *)
(* code owners or reviewer groups: a new command naming one is refused,    *)
(* and a stored head naming one denies at decide.                          *)
(***************************************************************************)
DocIds == {<<"floor", None>>, <<"trusted", None>>}
            \cup {<<t, r>> : t \in {"labels", "rules", "bind", "head"}, r \in Repos}

VARIABLES
    commRole,   \* commRole[k]: "none" (not admitted, or banned), "member", "admin"
    chanRole,   \* chanRole[ch][k]: k's role in channel ch
    archived,   \* archived[ch]: channel ch is archived
    owner,      \* owner[a]: the first owner recorded for agent a, or None
    grants,     \* live grants: <<agent, repo or "*", channel role>>
    gov,        \* gov[d]: the name of governance document d's current body
    ver,        \* ver[d]: how many commands have replaced d
    sent,       \* every command ever signed; anyone may deliver one again
    govlog,     \* the record of governance: every command applied, in order
    refs,       \* refs[r][f]: the commit ref f of repo r names, or NoCommit
    visible,    \* visible[r]: commits a reader of r may be shown
    pushed,     \* <<key, repo, commit>>: the relay's record of who brought what
    brought,    \* the same, as it happened (history, for the properties)
    pending,    \* received pushes not yet judged
    reserved,   \* accepted pushes waiting to publish: [p, rec], one per repo
    approvals,  \* [by, repo, ref, head, base, issuer]
    posts,      \* admitted check statements and their audit sequences
    receipts,   \* the record of decisions
    audit,      \* the record of reads
    act         \* the step just taken (history, for the properties)

govVars == <<commRole, chanRole, archived, owner, grants, gov, ver, sent, govlog>>
gitVars == <<refs, visible, pushed, brought, pending, reserved, approvals, posts>>
vars    == <<govVars, gitVars, receipts, audit, act>>

Floor       == Content[gov[<<"floor", None>>]]
Trusted     == Content[gov[<<"trusted", None>>]]
LabelsOf(r) == Content[gov[<<"labels", r>>]]
RulesOf(r)  == Content[gov[<<"rules", r>>]]
ChanOf(r)   == Content[gov[<<"bind", r>>]]

\* Repo r has an accepted push waiting to publish.  An authority write that
\* could change its judgment waits until it publishes or is abandoned.
Fenced(r) == \E x \in reserved : x.p.repo = r
ChanFenced(ch) == \E r \in Repos : ChanOf(r) = ch /\ Fenced(r)

Init ==
    /\ commRole = Init_.commRole
    /\ chanRole = Init_.chanRole
    /\ archived = [ch \in Channels |-> FALSE]
    /\ owner = Init_.owner
    /\ grants = Init_.grants
    /\ gov = Init_.gov
    /\ ver = [d \in DocIds |-> 0]
    /\ sent = {}
    /\ govlog = {}
    /\ refs = Init_.refs
    /\ visible = Init_.visible
    /\ pushed = Init_.pushed
    /\ brought = Init_.pushed
    /\ pending = {}
    /\ reserved = {}
    /\ approvals = {}
    /\ posts = {}
    /\ receipts = {}
    /\ audit = {}
    /\ act = [kind |-> "init"]

-----------------------------------------------------------------------------
(***************************************************************************)
(* The relay's evaluator.                                                  *)
(***************************************************************************)

\* The person an act is credited to: an agent with a recorded owner counts
\* as its owner; any other key, an agent with none included, as itself.
\* The relay flattens current Git ownership to its controller before Decide.
\* Cycles and paths beyond 16 edges cannot authorize a current land.
Principal(k) ==
    IF k \in Agents /\ "agent-is-own-principal" \notin Faults
       /\ (owner[k] # None \/ "unowned-agent-unattributed" \in Faults)
    THEN owner[k] ELSE k

Owned(k) == k \in Agents /\ owner[k] # None

CoversRepo(g, r) == g[2] \in {r, "*"}

\* The highest role a grant may credit in repo r: the lowest ceiling the
\* floor sets for one of r's protected labels, or admin where it sets none.
\* The same ceiling bounds issue and use.
Caps(r) == {x \in Floor : x.req = "grant-cap" /\ x.scope \in LabelsOf(r)}
Ceiling(r) ==
    IF Caps(r) = {} THEN "admin"
    ELSE CHOOSE l \in {x.check : x \in Caps(r)} : \A x \in Caps(r) : Rank[l] <= Rank[x.check]

\* The role a live grant from k's owner credits k with in repo r: the
\* highest level among k's grants for r, capped by the owner's role there.
ViaGrant(k, r) ==
    LET ch == ChanOf(r)
        levels == {IF "grant-level-ignored" \in Faults THEN "admin" ELSE x[3] :
                     x \in {x \in grants : x[1] = k /\ (CoversRepo(x, r) \/ "grant-any-repo" \in Faults)}}
        level == IF levels = {} THEN "none" ELSE CHOOSE l \in levels : \A l2 \in levels : Rank[l] >= Rank[l2]
    IN IF ~Owned(k) THEN "none"
       ELSE IF "grant-uncapped" \in Faults THEN level
       ELSE MinRole(MinRole(level, IF "writer-owner-grants" \in Faults /\ chanRole[ch][owner[k]] = "writer"
                                   THEN "admin" ELSE Level(chanRole[ch][owner[k]])),
                    IF "grant-cap-ignored" \in Faults THEN "admin" ELSE Ceiling(r))

\* The role the relay credits k with in repo r: the higher of k's own role
\* in the repo's bound channel and, for an owned agent, what a live grant
\* gives it.  A ban of k, or of its recorded owner, credits nothing, and so
\* does k being a writer of the channel.
CreditedRole(k, r) ==
    LET ch == ChanOf(r) IN
    IF commRole[k] = "none" THEN "none"
    ELSE IF "announcer-is-owner" \in Faults /\ k = RepoKey[r] THEN "admin"
    ELSE IF "owner-borrows-agent-repo" \in Faults
            /\ RepoKey[r] \in Agents /\ owner[RepoKey[r]] = k THEN "admin"
    ELSE IF Owned(k) /\ commRole[owner[k]] = "none" /\ "owner-ban-ignored" \notin Faults THEN "none"
    ELSE IF chanRole[ch][k] = "writer" /\ "writer-reads" \notin Faults THEN "none"
    ELSE IF Owned(k) /\ "agent-uses-owner" \in Faults THEN Level(chanRole[ch][owner[k]])
    ELSE MaxRole(Level(chanRole[ch][k]), ViaGrant(k, r))

Holds(k, r, n) == Rank[CreditedRole(k, r)] >= Rank[n]

\* Who may replace a governance document.
MayCommand(k, d) ==
    LET r == d[2] IN
    /\ d[1] \in {"floor", "trusted", "labels"} /\ Owned(k) => commRole[owner[k]] = "admin"
    /\ CASE d[1] \in {"floor", "trusted"} ->
               commRole[k] = "admin"
                 \/ ("repo-admin-floor" \in Faults /\ \E x \in Repos : Holds(k, x, "admin"))
         [] d[1] = "labels" ->
               commRole[k] = "admin" \/ ("repo-admin-labels" \in Faults /\ Holds(k, r, "admin"))
         [] d[1] = "rules" -> Holds(k, r, "admin")
         [] d[1] = "head" ->
               Holds(k, r, "admin") \/ ("head-by-maintainer" \in Faults /\ k = RepoKey[r])
         [] d[1] = "bind" ->
               Holds(k, r, "admin") \/ ("announcer-rebinds" \in Faults /\ k = RepoKey[r])

\* A rebind of r must also come from an admin of the channel it binds to,
\* in its own right: a grant for r reaches r, not that channel.
MayBindTo(k, r, ch) ==
    \/ commRole[k] # "none" /\ chanRole[ch][k] = "admin"
    \/ "announcer-rebinds" \in Faults
    \/ /\ "bind-dest-by-grant" \in Faults /\ Owned(k) /\ commRole[owner[k]] # "none"
       /\ chanRole[ch][owner[k]] = "admin"
       /\ \E x \in grants : x[1] = k /\ x[2] = r /\ x[3] = "admin"

FloorOn(r, f) ==
    {x \in Floor : /\ x.ref = f
                   /\ x.scope = "all" \/ x.scope \in LabelsOf(r)
                   /\ f \in Branches \/ "branches-only" \notin Faults}
RepoOn(r, f) == {x \in RulesOf(r) : x.ref = f}
EffectiveRules(r, f) ==
    IF "repo-overrides-floor" \in Faults /\ RepoOn(r, f) # {}
    THEN RepoOn(r, f) ELSE FloorOn(r, f) \cup RepoOn(r, f)

UpdateKind(c) ==
    IF c.old = NoCommit THEN "create"
    ELSE IF c.new = NoCommit THEN "delete"
    ELSE IF c.old \in Ancestry(c.new) THEN "ff" ELSE "nonff"

\* With no rule: members create refs and fast-forward branches; moving a
\* tag, rewriting history and deleting take an admin (git_perms.rs).
DefaultNeed(c) ==
    IF UpdateKind(c) = "create" \/ (UpdateKind(c) = "ff" /\ c.ref \in Branches)
    THEN "member" ELSE "admin"

Need(r, c) ==
    IF \E x \in EffectiveRules(r, c.ref) : x.req = "admin-push" THEN "admin" ELSE DefaultNeed(c)

\* The commits a push brings.  They sit in quarantine until it lands.
Incoming(p) == UNION {Ancestry(c.new) : c \in p.cmds} \ visible[p.repo]
Scanned(p) ==
    CASE "scan-tip-only" \in Faults -> Incoming(p) \cap {c.new : c \in p.cmds}
      [] "scan-governed-only" \in Faults ->
            Incoming(p) \cap UNION {Ancestry(c.new) : c \in {c \in p.cmds : EffectiveRules(p.repo, c.ref) # {}}}
      [] OTHER -> Incoming(p)

\* Whose work a ref change carries: every key that ever brought one of its
\* commits to a ref of the repo, and the pusher.
Brings(c) == Ancestry(c.new) \ Ancestry(c.old)

\* What a push brings to the repo: its commits that no ref in force
\* reaches.  A commit that is visible but on no ref (a deleted branch) is
\* brought again by whoever puts it back; pointing a ref at a commit
\* another ref already carries brings nothing.
InForce(r) == UNION {Ancestry(refs[r][f]) : f \in Refs}
RepoNew(p) == UNION {Ancestry(c.new) : c \in p.cmds} \ InForce(p.repo)
\* The verified signers of the commits a ref change brings.
Signers(c) == {SignedBy[x] : x \in Brings(c)} \ {None}
Authors(p, c) ==
    {Principal(e[1]) : e \in {e \in pushed : e[2] = p.repo /\ e[3] \in Brings(c)}}
      \cup (IF Brings(c) # {} THEN {Principal(p.by)} ELSE {})
      \cup (IF "signer-not-author" \in Faults THEN {}
            ELSE {IF "signer-not-principal" \in Faults THEN k ELSE Principal(k) : k \in Signers(c)})

IsCheckKey(k) == \E n \in CheckNames : <<n, k>> \in Trusted

FreshTarget(r, f) == \E x \in EffectiveRules(r, f) : x.req = "fresh-target"

\* An approval counts for a ref change only if it names the repo, the ref,
\* the exact new commit and, under a fresh-target rule, the current tip.
Bound(a, p, c) ==
    /\ a.repo = p.repo \/ "evidence-any-repo" \in Faults
    /\ a.ref = c.ref \/ "evidence-any-ref" \in Faults
    /\ a.head = c.new \/ ("stale-approval" \in Faults /\ a.head \in Ancestry(c.new))
    /\ FreshTarget(p.repo, c.ref) /\ "target-tip-ignored" \notin Faults => a.base = c.old

\* Who may fill a human approval: a key with no recorded owner that is not
\* a trusted check, may write the repo now, and did none of the work.
\* Distinct keys count as distinct people: the relay knows no more.  It
\* knows an agent only by its recorded owner, so this is the property's
\* People only if every agent's first approval carries its attestation,
\* which records the owner (Approve).  An agent that never presents one is
\* a person to the relay, unless the community enforces NIP-FI: then the
\* assertion that admitted the approval states its signer's class, and only
\* a person's fills the slot.  Elsewhere MCGitGovernance assumes no agent
\* goes unattested.
HumanSlot(a, p, c) ==
    /\ ~Owned(a.by) \/ "agent-approves" \in Faults
    /\ ~Attested \/ a.issuer = "person" \/ "unattested-approves" \in Faults
    /\ ~IsCheckKey(a.by) \/ "ci-as-human" \in Faults
    /\ IF "eligibility-at-approve" \in Faults THEN a.held ELSE Holds(a.by, p.repo, "member")
    /\ Principal(a.by) \notin Authors(p, c) \/ "self-approval" \in Faults

Counted(p, c) ==
    {a.by : a \in {a \in approvals : Bound(a, p, c) /\ HumanSlot(a, p, c)}}

CheckProducers(x) ==
    {k \in Keys :
        /\ x.pin = None \/ k = x.pin \/ "other-producer-satisfies-pin" \in Faults
        /\ \/ <<x.check, k>> \in Trusted
           \/ "untrusted-check" \in Faults
           \/ "trusted-for-any-check" \in Faults /\ IsCheckKey(k)}

MatchesCheck(q, x, p, c) ==
    /\ q.repo = p.repo /\ q.context = x.context
    /\ CASE x.context = "commit" -> q.head = c.new
         [] x.context = "target" -> /\ q.head = c.new /\ q.ref = c.ref
                                    /\ q.base = c.old \/ "check-any-target" \in Faults
         [] x.context = "merge"  -> /\ q.ref = c.ref /\ q.base = c.old
                                    /\ q.merge = c.new \/ "merge-oid-ignored" \in Faults

TrustedPosts(x, p, c) ==
    {q \in posts : q.name = x.check /\ q.by \in CheckProducers(x) /\ MatchesCheck(q, x, p, c)}

RunNumber(q) == IF q.signed THEN q.run ELSE q.seq

NewerRun(later, earlier) ==
    IF "arrival-picks-run" \in Faults THEN later.seq > earlier.seq
    ELSE IF "first-pass-wins" \in Faults /\ ~earlier.signed /\ ~later.signed
         THEN later.seq < earlier.seq
    ELSE IF later.signed = earlier.signed THEN RunNumber(later) > RunNumber(earlier)
    ELSE later.signed

CurrentCheckRows(x, p, c) ==
    LET eligible == TrustedPosts(x, p, c)
        comparable == IF "rerun-supersedes-other-check" \in Faults
                      THEN {q \in posts : MatchesCheck(q, x, p, c)}
                      ELSE eligible
    IN {q \in eligible :
          ~\E later \in comparable :
              /\ later.by = q.by /\ NewerRun(later, q)
              /\ ~("late-run-counts" \in Faults /\ q.status = "passed"
                   /\ later.seq < q.seq /\ later.status = "pending")}

CheckCredits(x, p, c) ==
    LET current == CurrentCheckRows(x, p, c) IN
    {q \in current : q.status = "passed"
                     /\ ~\E row \in current : row.by = q.by /\ row.status = "failed"}

CheckPasses(x, p, c) ==
    LET current == CurrentCheckRows(x, p, c)
        passing == CheckCredits(x, p, c)
    IN /\ passing # {}
       /\ {q.by : q \in current} = {q.by : q \in passing}

\* Code owners come from the ref being changed, never from the change.
OwnersFor(c) == IF "codeowners-from-change" \in Faults THEN CodeOwners[c.new] ELSE CodeOwners[c.old]

Meets(x, p, c) ==
    CASE x.req = "admin-push"   -> TRUE   \* folded into Need
      [] x.req = "no-force"     -> UpdateKind(c) # "nonff"
      [] x.req = "no-delete"    -> UpdateKind(c) # "delete"
      [] x.req = "review"       -> Cardinality(Counted(p, c)) >= x.n
      [] x.req = "fresh-target" -> TRUE   \* folded into Bound
      [] x.req = "check"        -> CheckPasses(x, p, c)
      [] x.req = "codeowners"   -> OwnersFor(c) = {} \/ Counted(p, c) \cap OwnersFor(c) # {}
      [] x.req = "signed-commits" ->
            \A y \in Brings(c) : SignedBy[y] # None \/ "unsigned-lands-under-signed-rule" \in Faults
      [] OTHER                  -> "skip-unknown" \in Faults

RefOk(p, c) ==
    /\ ~archived[ChanOf(p.repo)] \/ "archive-ignored" \in Faults
    /\ c.old = refs[p.repo][c.ref]
    /\ Holds(p.by, p.repo, Need(p.repo, c))
    /\ \A x \in EffectiveRules(p.repo, c.ref) : Meets(x, p, c)

\* A push lands whole or not at all.
Gate(p) ==
    /\ Scanned(p) \cap Secret = {}
    /\ IF "any-ref-decides" \in Faults THEN \E c \in p.cmds : RefOk(p, c)
                                       ELSE \A c \in p.cmds : RefOk(p, c)

\* What the relay acts on: the gate now, or, under the seeded error, the
\* gate as it stood when the push was received.
Verdict(p) == IF "authority-at-receive" \in Faults THEN p.pre ELSE Gate(p)

-----------------------------------------------------------------------------
(***************************************************************************)
(* Governance: commands, roles, agents.                                    *)
(*                                                                         *)
(* Any key may sign a command, and anyone holding a signed command may     *)
(* deliver it again, any number of times.  The relay applies a delivery    *)
(* only if the command names the version it replaces and its signer holds  *)
(* the authority now.                                                      *)
(***************************************************************************)

Sign(k, d, b) ==
    LET m == [by |-> k, doc |-> d, body |-> b, prev |-> ver[d],
              could |-> "authority-at-sign" \in Faults /\ MayCommand(k, d)]
    IN
    /\ ~\E x \in sent : x.by = k /\ x.doc = d /\ x.body = b
    /\ sent' = sent \cup {m}
    /\ act' = [kind |-> "sign"]
    /\ UNCHANGED <<archived, commRole, chanRole, owner, grants, gov, ver, govlog, gitVars, receipts, audit>>

\* A delivery of command m applied to document d.  The command names its
\* document, so d is m.doc; the seeded error "command-unbound" lets it
\* land on another document of the same type.
Deliver(m, d) ==
    /\ d = m.doc \/ ("command-unbound" \in Faults /\ d[1] = m.doc[1])
    /\ m.prev = ver[d] \/ "freshness-window-only" \in Faults
    /\ IF "authority-at-sign" \in Faults THEN m.could ELSE MayCommand(m.by, d)
    /\ d[1] = "bind" => MayBindTo(m.by, d[2], Content[m.body])
    /\ IF d[2] = None /\ "fence-nominal" \notin Faults THEN reserved = {} ELSE ~Fenced(d[2])
    /\ gov' = [gov EXCEPT ![d] = m.body]
    /\ ver' = [ver EXCEPT ![d] = @ + 1]
    /\ govlog' = IF "unrecorded-governance" \in Faults THEN govlog
                 ELSE govlog \cup {[cmd |-> m, doc |-> d, ver |-> ver[d]]}
    /\ act' = [kind |-> "govern", cmd |-> m, doc |-> d]
    /\ UNCHANGED <<archived, commRole, chanRole, owner, grants, sent, gitVars, receipts, audit>>

\* A channel admin adds, removes or re-roles a member: a key admitted, with
\* an admitted owner if it has one, whose own role in the channel is admin.
\* A grant reaches a repo, not its channel, so it never makes an agent a
\* channel admin.
ChannelAdmin(k, ch) ==
    /\ commRole[k] # "none"
    /\ Owned(k) => commRole[owner[k]] # "none"
    /\ \/ chanRole[ch][k] = "admin"
       \/ "grant-admins-channel" \in Faults /\ \E r \in Repos : ChanOf(r) = ch /\ Holds(k, r, "admin")

SetRole(k, x) ==
    /\ ChannelAdmin(k, x[1]) /\ ~ChanFenced(x[1])
    /\ chanRole[x[1]][x[2]] # x[3]
    /\ chanRole' = [chanRole EXCEPT ![x[1]][x[2]] = x[3]]
    /\ act' = [kind |-> "role", by |-> k, ch |-> x[1]]
    /\ UNCHANGED <<archived, commRole, owner, grants, gov, ver, sent, govlog, gitVars, receipts, audit>>

\* A community ban suspends the key's authority on both routes.
Ban(x) ==
    /\ commRole[x[1]] = "admin" /\ x[1] # x[2] /\ commRole[x[2]] # "none"
    /\ reserved = {} \/ "ban-unfenced" \in Faults
    /\ commRole' = [commRole EXCEPT ![x[2]] = "none"]
    /\ act' = [kind |-> "ban", by |-> x[1]]
    /\ UNCHANGED <<archived, chanRole, owner, grants, gov, ver, sent, govlog, gitVars, receipts, audit>>

\* An agent presents an owner attestation.  The community keeps the first
\* owner it recorded; a later attestation naming someone else changes nothing.
Register(g) ==
    /\ owner[g[1]] # g[2]
    /\ owner[g[1]] = None \/ "owner-replaceable" \in Faults
    /\ reserved = {}
    /\ owner' = [owner EXCEPT ![g[1]] = g[2]]
    /\ act' = [kind |-> "register"]
    /\ UNCHANGED <<archived, commRole, chanRole, grants, gov, ver, sent, govlog, gitVars, receipts, audit>>

\* A tuple represents a live delegation at one level. The recorded owner
\* is immutable; equal rows are abstracted to a single effective grant.
GrantWritable(g) == IF g[2] = "*" THEN reserved = {} ELSE ~Fenced(g[2])
IssueLevel(k, g) ==
    IF g[2] = "*" THEN TRUE ELSE Rank[Level(chanRole[ChanOf(g[2])][k])] >= Rank[g[3]]
IssueCeiling(g) ==
    g[2] = "*" \/ Rank[Ceiling(g[2])] >= Rank[g[3]] \/ "grant-cap-at-use-only" \in Faults
ScopeAdmin(k, g) ==
    /\ ~Owned(k) /\ commRole[k] # "none"
    /\ IF g[2] = "*" THEN commRole[k] = "admin" ELSE chanRole[ChanOf(g[2])][k] = "admin"

Grant(k, g) ==
    /\ g \notin grants /\ ~Owned(k) /\ commRole[k] # "none"
    /\ owner[g[1]] = k \/ "issue-by-nonowner" \in Faults
    /\ IssueLevel(k, g) /\ IssueCeiling(g) /\ GrantWritable(g)
    /\ grants' = grants \cup {g}
    /\ act' = [kind |-> "grant", by |-> k, grant |-> g]
    /\ UNCHANGED <<archived, commRole, chanRole, owner, gov, ver, sent, govlog, gitVars, receipts, audit>>

Revoke(k, g) ==
    /\ GrantWritable(g)
    /\ \/ k = owner[g[1]] \/ ScopeAdmin(k, g)
       \/ "revoke-by-outsider" \in Faults
       \/ /\ "repo-admin-revokes-wildcard" \in Faults /\ g[2] = "*"
          /\ \E r \in Repos : chanRole[ChanOf(r)][k] = "admin"
    /\ grants' = grants \ {g}
    /\ act' = [kind |-> "revoke", by |-> k, grant |-> g]
    /\ UNCHANGED <<archived, commRole, chanRole, owner, gov, ver, sent, govlog, gitVars, receipts, audit>>

\* Grants expire, any number at the same moment.  Expiry needs no one to
\* act and waits for nothing, so a push accepted under a grant can publish
\* after the grant lapsed.
Expire(G) ==
    /\ grants' = grants \ G
    /\ act' = [kind |-> "expire"]
    /\ UNCHANGED <<archived, commRole, chanRole, owner, gov, ver, sent, govlog, gitVars, receipts, audit>>

\* A channel admin edits the channel's own topic labels.  They describe the
\* channel; they are not the repo's protected labels.
ChannelTag(k, r, b) ==
    /\ Holds(k, r, "admin")
    /\ gov' = IF "channel-tags-protect" \in Faults
              THEN [gov EXCEPT ![<<"labels", r>>] = b] ELSE gov
    /\ act' = [kind |-> "channel-tag"]
    /\ UNCHANGED <<archived, commRole, chanRole, owner, grants, ver, sent, govlog, gitVars, receipts, audit>>

\* The repo's channel is archived: its refs freeze, its roles stay.  The
\* record outlives it.
Archive(r) ==
    /\ ~archived[ChanOf(r)]
    /\ ~ChanFenced(ChanOf(r))
    /\ archived' = [archived EXCEPT ![ChanOf(r)] = TRUE]
    /\ receipts' = IF "archive-drops-record" \in Faults
                   THEN {x \in receipts : x.repo # r} ELSE receipts
    /\ act' = [kind |-> "archive"]
    /\ UNCHANGED <<commRole, chanRole, owner, grants, gov, ver, sent, govlog, gitVars, audit>>

-----------------------------------------------------------------------------
(***************************************************************************)
(* Changes: pushes, evidence, the decision, reads.                         *)
(***************************************************************************)

\* Pushes received and not yet published or abandoned.
Waiting == pending \cup {x.p : x \in reserved}

\* A key pushes.  The commits go to quarantine and the ref changes wait for
\* the decision.  One push per key at a time.  pre is the verdict as it
\* stood on receipt; only the seeded error "authority-at-receive" uses it.
Propose(e) ==
    LET cmds == {[ref |-> x[1], old |-> refs[e[2]][x[1]], new |-> x[2]] : x \in e[3]}
        p0 == [by |-> e[1], repo |-> e[2], cmds |-> cmds]
    IN
    /\ ~\E q \in Waiting : q.by = e[1]
    /\ \A c \in cmds : c.old # c.new
    /\ pending' = pending \cup {[by |-> e[1], repo |-> e[2], cmds |-> cmds,
                                 pre |-> "authority-at-receive" \in Faults /\ Gate(p0)]}
    /\ visible' = IF "visible-before-scan" \in Faults
                  THEN [visible EXCEPT ![e[2]] = @ \cup Incoming(p0)] ELSE visible
    /\ act' = [kind |-> "push"]
    /\ UNCHANGED <<govVars, refs, pushed, brought, reserved, approvals, posts, receipts, audit>>

\* A review approves a commit for a ref.  It records the ref's tip as the
\* reviewer saw it, and whether the reviewer could write the repo then
\* (only the seeded error "eligibility-at-approve" reads that).  The relay
\* is looser: it takes an approval of any commit, shown or not, naming any
\* tip, and binds it only at the decision.  A review that names its base
\* (a sixth component) is that form, and the "named" scenario exercises
\* it.  The other scenarios keep the narrower step on purpose: an approval
\* free to name any tip can always name the right one, so no check there
\* could catch "target-tip-ignored", and approving unshown commits
\* multiplies the review scenario's states.  An attestation on it records
\* the agent's owner if none is recorded, as Register does and under the
\* same fence.  Under NIP-FI the approval keeps the class its assertion
\* stated, and a replay of it keeps the class first recorded.
Approve(e) ==
    LET named == 6 \in DOMAIN e
        mint == /\ e[1] \in Agents /\ e[5] # None /\ owner[e[1]] = None
                /\ "evidence-drops-owner" \notin Faults IN
    /\ named \/ e[4] \in visible[e[2]]
    /\ mint => reserved = {}
    /\ owner' = IF mint THEN [owner EXCEPT ![e[1]] = e[5]] ELSE owner
    /\ approvals' = approvals \cup
         {[by |-> e[1], repo |-> e[2], ref |-> e[3], head |-> e[4],
           base |-> IF named THEN e[6] ELSE refs[e[2]][e[3]],
           held |-> "eligibility-at-approve" \in Faults /\ Holds(e[1], e[2], "member"),
           issuer |-> IF ~Attested THEN None ELSE IF e[1] \in People THEN "person" ELSE "agent"]}
    /\ act' = [kind |-> "approve"]
    /\ UNCHANGED <<archived, commRole, chanRole, grants, gov, ver, sent, govlog,
                   refs, visible, pushed, brought, pending, reserved, posts, receipts, audit>>

\* Admission binds the same fields that the gate can judge. The merge's
\* signed head is provenance; one merge OID has one run stream per producer.
CheckKey(q) ==
    <<q.by, q.name, q.repo, q.context,
      CASE q.context = "commit" -> <<q.head>>
        [] q.context = "target" -> <<q.ref, q.head, q.base>>
        [] q.context = "merge"  -> <<q.ref, q.base, q.merge>>>>

PostRow(e, seq) ==
    [seq |-> seq, by |-> e.by, name |-> e.name, repo |-> e.repo, context |-> e.context,
     ref |-> e.ref, head |-> e.head, base |-> e.base, merge |-> e.merge,
     signed |-> e.signed, run |-> e.run, status |-> e.status]

\* Exact repeats and pending after terminal succeed without changing state.
\* They are stuttering steps, already allowed by Spec. Conflicting terminal
\* results are refused. Finishing an older run still appends to history.
\* A signed v1 event has no run number. Its model run identifies the event.
\* Exact repeats are no-ops. Every v2 run outranks every v1 event.
\* The wire's integer bound is outside this model; the instances fix small runs.
Post(e) ==
    LET run == {q \in posts : q.signed = e.signed /\ q.run = e.run /\ CheckKey(q) = CheckKey(e)} IN
    /\ e.run \in Nat /\ 1 <= e.run
    /\ e.signed \/ (e.context = "commit" /\ e.status \in {"passed", "failed"})
    /\ ~Fenced(e.repo) \/ "check-admission-unfenced" \in Faults
    /\ ~\E q \in run : q.status = e.status
    /\ \/ ~\E q \in run : q.status # "pending"
       \/ "terminal-undone" \in Faults
    /\ posts' = posts \cup {PostRow(e, Cardinality(posts))}
    /\ act' = [kind |-> "post"]
    /\ UNCHANGED <<govVars, refs, visible, pushed, brought, pending, reserved, approvals, receipts, audit>>

\* The receipt names who acted and for whom, every ref change, the verdict,
\* the rules in force for each ref, the verified signers of what it brings,
\* and the approvals and check results counted for each.  Decision is the receipt without its place in the
\* record; Stamp gives it one.
EvidenceFor(p, c) ==
    LET rules == EffectiveRules(p.repo, c.ref)
        eligible == {a \in approvals :
            /\ Bound(a, p, c) /\ HumanSlot(a, p, c)
            /\ \E x \in rules : x.req = "review" \/ (x.req = "codeowners" /\ a.by \in OwnersFor(c))}
    IN {CHOOSE a \in eligible : a.by = k : k \in {a.by : a \in eligible}}

\* Another ref change of the same push, if it has one (for a seeded error).
OtherCmd(p, c) == IF \E d \in p.cmds : d # c THEN CHOOSE d \in p.cmds : d # c ELSE c

Decision(p, ok) ==
    [by |-> p.by, for |-> Principal(p.by), repo |-> p.repo, cmds |-> p.cmds, ok |-> ok,
     rules |-> {<<c.ref, EffectiveRules(p.repo, c.ref)>> : c \in p.cmds},
     signers |-> CASE "receipt-omits-signers" \in Faults -> {}
                   [] "receipt-swaps-signers" \in Faults ->
                        UNION {{<<c.ref, k>> : k \in Signers(OtherCmd(p, c))} : c \in p.cmds}
                   [] OTHER -> UNION {{<<c.ref, k>> : k \in Signers(c)} : c \in p.cmds},
     evidence |-> IF "receipt-omits-evidence" \in Faults THEN {}
                  ELSE UNION {EvidenceFor(p, c) : c \in p.cmds},
     checks   |-> IF "receipt-omits-checks" \in Faults THEN {}
                  ELSE UNION {UNION {CheckCredits(x, p, c) :
                              x \in {x \in EffectiveRules(p.repo, c.ref) : x.req = "check"}} :
                              c \in p.cmds}]

Stamp(x, n) ==
    [seq |-> n, by |-> x.by, for |-> x.for, repo |-> x.repo, cmds |-> x.cmds, ok |-> x.ok,
     rules |-> x.rules, signers |-> x.signers, evidence |-> x.evidence, checks |-> x.checks]

Receipt(p, ok) == Stamp(Decision(p, ok), Cardinality(receipts))

\* The decision, in two steps.  Accept judges the push against the roles,
\* grants, rules and evidence in force now.  A refusal discards its commits
\* and is receipted at once.  An acceptance reserves the push with the
\* receipt it will carry, and no other push of the repo is judged until it
\* publishes or is abandoned.  Publish moves every ref the push names,
\* releases its commits and writes the reserved receipt.  Abort abandons
\* the reservation (the relay died before it committed) and leaves no trace.
\* Drop is a push the relay never judged (it died first): no one is told
\* anything, and nothing is recorded.
Accept(p) ==
    /\ Verdict(p) => ~Fenced(p.repo) \/ "unfenced-accept" \in Faults
    /\ pending' = pending \ {p}
    /\ IF Verdict(p)
       THEN /\ reserved' = reserved \cup {[p |-> p, rec |-> Decision(p, TRUE)]}
            /\ receipts' = IF "receipt-at-accept" \in Faults
                           THEN receipts \cup {Receipt(p, TRUE)} ELSE receipts
            /\ UNCHANGED visible
       ELSE /\ visible' = IF "release-on-refusal" \in Faults
                          THEN [visible EXCEPT ![p.repo] = @ \cup Incoming(p)] ELSE visible
            /\ receipts' = IF "no-receipt-on-refusal" \in Faults
                           THEN receipts ELSE receipts \cup {Receipt(p, FALSE)}
            /\ UNCHANGED reserved
    /\ act' = [kind |-> "accept", p |-> p, ok |-> Verdict(p)]
    /\ UNCHANGED <<govVars, refs, pushed, brought, approvals, posts, audit>>

Publish(x) ==
    LET p == x.p IN
    /\ refs' = [refs EXCEPT ![p.repo] =
                  [f \in Refs |-> IF \E c \in p.cmds : c.ref = f
                                  THEN (CHOOSE c \in p.cmds : c.ref = f).new
                                  ELSE refs[p.repo][f]]]
    /\ visible' = [visible EXCEPT ![p.repo] = @ \cup Incoming(p)]
    /\ pushed' = pushed \cup {<<p.by, p.repo, y>> : y \in
                     IF "pusher-of-new-only" \in Faults THEN Incoming(p)
                     ELSE RepoNew(p)}
    /\ brought' = brought \cup {<<p.by, p.repo, y>> : y \in RepoNew(p)}
    /\ reserved' = reserved \ {x}
    /\ receipts' = CASE "receipt-at-accept" \in Faults -> receipts
                     [] "receipt-at-publish" \in Faults -> receipts \cup {Receipt(p, TRUE)}
                     [] OTHER -> receipts \cup {Stamp(x.rec, Cardinality(receipts))}
    /\ act' = [kind |-> "publish", p |-> p]
    /\ UNCHANGED <<govVars, pending, approvals, posts, audit>>

Abort(x) ==
    /\ reserved' = reserved \ {x}
    /\ receipts' = IF "abort-receipted" \in Faults
                   THEN receipts \cup {Stamp(x.rec, Cardinality(receipts))} ELSE receipts
    /\ act' = [kind |-> "abort", p |-> x.p]
    /\ UNCHANGED <<govVars, refs, visible, pushed, brought, pending, approvals, posts, audit>>
Drop(p) ==
    /\ pending' = pending \ {p}
    /\ act' = [kind |-> "drop", p |-> p]
    /\ UNCHANGED <<govVars, refs, visible, pushed, brought, reserved, approvals, posts,
                   receipts, audit>>

\* Doors that show a repo's content: a fetch, the evidence views (review,
\* diff, check pages), and the relay-signed governance state of the repo.
Doors == {"fetch", "evidence", "state"}

MayRead(k, r, door) ==
    CASE door = "evidence" /\ "evidence-for-community" \in Faults -> commRole[k] # "none"
      [] door = "state" /\ "state-for-community" \in Faults       -> commRole[k] # "none"
      [] OTHER -> IF "read-skips-owner-admission" \in Faults
                  THEN commRole[k] # "none"
                       /\ Rank[MaxRole(Level(chanRole[ChanOf(r)][k]), ViaGrant(k, r))] >= Rank["guest"]
                  ELSE Holds(k, r, "guest")

Shown(r, door) ==
    IF door = "evidence" /\ "evidence-shows-quarantine" \in Faults
    THEN visible[r] \cup UNION {Incoming(p) : p \in {p \in pending : p.repo = r}}
    ELSE visible[r]

Read(k, r, door) ==
    /\ MayRead(k, r, door)
    /\ audit' = IF "unrecorded-read" \in Faults THEN audit
                ELSE audit \cup {[seq |-> Cardinality(audit), by |-> k, repo |-> r, door |-> door]}
    /\ act' = [kind |-> "read", by |-> k, repo |-> r, door |-> door, shown |-> Shown(r, door)]
    /\ UNCHANGED <<govVars, gitVars, receipts>>

Next ==
    \/ \E x \in GovChoices : Sign(x[1], x[2], x[3])
    \/ \E m \in sent, d \in DocIds : Deliver(m, d)
    \/ \E x \in RoleChanges, k \in Keys : SetRole(k, x)
    \/ \E x \in Bans : Ban(x)
    \/ \E g \in Registrations : Register(g)
    \/ \E g \in GrantChoices, k \in Keys : Grant(k, g)
    \/ \E g \in grants, k \in Keys : Revoke(k, g)
    \/ \E G \in SUBSET grants : G # {} /\ Expire(G)
    \/ \E x \in TagChoices : ChannelTag(x[1], x[2], x[3])
    \/ \E r \in Archives : Archive(r)
    \/ \E e \in Proposals : Propose(e)
    \/ \E e \in Reviews : Approve(e)
    \/ \E e \in Posts : Post(e)
    \/ \E x \in ReadChoices : Read(x[1], x[2], x[3])
    \/ \E p \in pending : Accept(p) \/ Drop(p)
    \/ \E x \in reserved : Publish(x) \/ Abort(x)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(***************************************************************************)
(* The promises, stated without the evaluator.                             *)
(***************************************************************************)

TypeOK ==
    /\ commRole \in [Keys -> {"none", "member", "admin"}]
    /\ chanRole \in [Channels -> [Keys -> ChanRoles]]
    /\ archived \in [Channels -> BOOLEAN]
    /\ owner \in [Agents -> People \cup {None}]
    /\ grants \subseteq Agents \X (Repos \cup {"*"}) \X (Levels \ {"none"})
    /\ refs \in [Repos -> [Refs -> CommitOrNone]]
    /\ \A r \in Repos : visible[r] \subseteq Commits /\ ChanOf(r) \in Channels
    /\ \A q \in posts :
        /\ q.by \in Keys /\ q.name \in CheckNames /\ q.repo \in Repos
        /\ q.context \in {"commit", "target", "merge"} /\ q.ref \in Refs
        /\ q.head \in Commits /\ q.base \in CommitOrNone
        /\ q.merge \in (IF q.context = "merge" THEN Commits ELSE {NoCommit})
        /\ q.status \in {"pending", "passed", "failed"} /\ q.seq \in Nat
        /\ IF q.signed THEN q.run \in Nat /\ q.run > 0
           ELSE q.context = "commit" /\ q.status # "pending"
    /\ \A x \in receipts : x.for \in Keys

\* No ceiling the floor sets for one of repo r's labels is below level n.
CapsAllow(r, n) ==
    \A x \in Floor : x.req = "grant-cap" /\ x.scope \in LabelsOf(r) => Rank[x.check] >= Rank[n]

\* k may act at level n in repo r now.  Authority comes only from the
\* channel r is bound to, by one of two routes: k's own role there, or,
\* for an agent with a recorded owner, a live grant for r at level n or
\* above from an owner who holds level n there himself, where no ceiling
\* the floor sets for r is below n.  Neither k nor its owner is banned, and
\* a writer of the channel, k or its owner, holds no level there.
MayAct(k, r, n) ==
    LET ch == ChanOf(r) IN
    /\ commRole[k] # "none"
    /\ k \in Agents /\ owner[k] # None => commRole[owner[k]] # "none"
    /\ chanRole[ch][k] # "writer"
    /\ \/ Rank[Level(chanRole[ch][k])] >= Rank[n]
       \/ /\ k \in Agents /\ owner[k] # None
          /\ \E x \in grants : x[1] = k /\ CoversRepo(x, r) /\ Rank[x[3]] >= Rank[n]
          /\ Rank[Level(chanRole[ch][owner[k]])] >= Rank[n]
          /\ CapsAllow(r, n)

Person(k) == IF k \in Agents /\ owner[k] # None THEN owner[k] ELSE k

\* Every rule in force for ref f of repo r: the floor's rules for every
\* repo and for r's protected labels, and r's own rules.  None replaces
\* another.
Governing(r, f) ==
    {x \in Floor : x.ref = f /\ (x.scope = "all" \/ x.scope \in LabelsOf(r))}
        \cup {x \in RulesOf(r) : x.ref = f}

Kind(c) ==
    IF c.old = NoCommit THEN "create" ELSE IF c.new = NoCommit THEN "delete"
    ELSE IF c.old \in Ancestry(c.new) THEN "ff" ELSE "nonff"

\* Commits a push brings that the repo has not shown anyone.
New(p) == UNION {Ancestry(c.new) : c \in p.cmds} \ visible[p.repo]

\* The keys whose verified signatures the commits a ref change brings carry.
SignedIn(c) == {SignedBy[y] : y \in Ancestry(c.new) \ Ancestry(c.old)} \ {None}

\* The people whose work a ref change carries: who brought its commits,
\* who pushes it, and who signed its commits.  An agent's is its owner's.
WorkOf(p, c) ==
    LET b == Ancestry(c.new) \ Ancestry(c.old) IN
    {Person(e[1]) : e \in {e \in brought : e[2] = p.repo /\ e[3] \in b}}
        \cup (IF b # {} THEN {Person(p.by)} ELSE {})
        \cup {Person(k) : k \in SignedIn(c)}

\* h may fill a human approval for this ref change now.
Reviewer(h, p, c) ==
    /\ \E a \in approvals :
          /\ a.by = h /\ a.repo = p.repo /\ a.ref = c.ref /\ a.head = c.new
          /\ (\E x \in Governing(p.repo, c.ref) : x.req = "fresh-target") => a.base = c.old
    /\ h \in People
    /\ \A n \in CheckNames : <<n, h>> \notin Trusted
    /\ MayAct(h, p.repo, "member")
    /\ h \notin WorkOf(p, c)

\* Independent statement of the check evidence a proposed update can use.
\* Compare each producer's own history on the bound subject, then quantify
\* over the current results of the producers named by the policy.
EvidenceForCheck(q, rule, p, c) ==
    /\ q.repo = p.repo /\ q.name = rule.check /\ q.context = rule.context
    /\ <<q.name, q.by>> \in Trusted
    /\ rule.pin \in {None, q.by}
    /\ (q.context = "commit" => q.head = c.new)
    /\ (q.context = "target" => q.ref = c.ref /\ q.head = c.new /\ q.base = c.old)
    /\ (q.context = "merge" => q.ref = c.ref /\ q.base = c.old /\ q.merge = c.new)

LatestTrustedRows(rule, p, c) ==
    LET eligible == {q \in posts : EvidenceForCheck(q, rule, p, c)} IN
    {q \in eligible :
        \A other \in eligible :
            other.by = q.by =>
                IF q.signed THEN (~other.signed \/ other.run <= q.run)
                ELSE ~other.signed /\ other.seq <= q.seq}

LatestTrustedPass(rule, p, c) ==
    LET current == LatestTrustedRows(rule, p, c) IN
    /\ \E q \in current : q.status = "passed"
    /\ \A q \in current :
         \E result \in current : result.by = q.by /\ result.status = "passed"
    /\ \A q \in current : q.status # "failed"

\* Each signed run can have one pending row and one terminal row, in that
\* order, regardless of when it was superseded. No-op submissions add none.
CheckRunsAdmitted ==
    \A q, other \in posts :
        /\ q.signed /\ other.signed /\ q.run = other.run /\ q.seq < other.seq
        /\ q.by = other.by /\ q.name = other.name /\ q.repo = other.repo
        /\ q.context = other.context
        /\ (q.context # "merge" => q.head = other.head)
        /\ (q.context # "commit" => q.ref = other.ref /\ q.base = other.base)
        /\ (q.context = "merge" => q.merge = other.merge)
        => q.status = "pending" /\ other.status # "pending"

Satisfied(x, p, c) ==
    CASE x.req = "admin-push"   -> MayAct(p.by, p.repo, "admin")
      [] x.req = "no-force"     -> Kind(c) # "nonff"
      [] x.req = "no-delete"    -> Kind(c) # "delete"
      [] x.req = "review"       -> Cardinality({h \in People : Reviewer(h, p, c)}) >= x.n
      [] x.req = "fresh-target" -> TRUE   \* a condition on approvals, above
      [] x.req = "check"        -> LatestTrustedPass(x, p, c)
      [] x.req = "codeowners"   -> CodeOwners[c.old] # {} =>
                                     \E h \in CodeOwners[c.old] : Reviewer(h, p, c)
      [] x.req = "signed-commits" ->
            \A y \in Ancestry(c.new) \ Ancestry(c.old) : SignedBy[y] # None
      [] OTHER                  -> FALSE

\* Without rules: members create refs and fast-forward branches; anything
\* else takes an admin.
Baseline(c) ==
    IF Kind(c) = "create" \/ (Kind(c) = "ff" /\ c.ref \in Branches) THEN "member" ELSE "admin"

Accepted(p) == act'.kind = "accept" /\ act'.p = p /\ act'.ok

\* Every push accepted was allowed, ref by ref, by the authority in force
\* at the step it was accepted: the pusher's role, an agent's grant and
\* owner, every rule that governs the ref, and evidence about exactly this
\* change from reviewers who may act now.
LandsUnderCurrentAuthority ==
    [][\A p \in pending : Accepted(p) =>
          \A c \in p.cmds :
             /\ ~archived[ChanOf(p.repo)]
             /\ c.old = refs[p.repo][c.ref]
             /\ MayAct(p.by, p.repo, Baseline(c))
             /\ \A x \in Governing(p.repo, c.ref) : Satisfied(x, p, c)]_vars

\* Refs move only when an accepted push publishes, all of its refs
\* together, from the values it was judged against to what it asked for.
RefsMoveOnlyByLanding ==
    [][\A r \in Repos : refs'[r] # refs[r] =>
          \E x \in reserved : LET p == x.p IN
                             /\ act'.kind = "publish" /\ act'.p = p /\ p.repo = r
                             /\ \A c \in p.cmds : c.old = refs[r][c.ref]
                             /\ \A f \in Refs :
                                  refs'[r][f] = IF \E c \in p.cmds : c.ref = f
                                                THEN (CHOOSE c \in p.cmds : c.ref = f).new
                                                ELSE refs[r][f]]_vars

\* What a repo has ever shown: its starting commits and what landed since.
Landed(r) == Init_.visible[r] \cup {e[3] : e \in {e \in brought : e[2] = r}}

\* Nothing a push brings is shown anywhere, through any door, until it
\* lands; and nothing that carries a detected secret ever lands.
QuarantineHolds ==
    /\ \A r \in Repos : visible[r] \subseteq Landed(r)
    /\ act.kind = "read" => act.shown \subseteq Landed(act.repo)
SecretsNeverShown ==
    /\ \A r \in Repos : visible[r] \cap Secret = {}
    /\ act.kind = "read" => act.shown \cap Secret = {}

RefsNameShownCommits ==
    \A r \in Repos, f \in Refs : refs[r][f] # NoCommit => refs[r][f] \in visible[r]

\* A ref that no-force and no-delete govern keeps its history: it always
\* names a descendant of what it named.
GuardedHistoryKept ==
    [][\A r \in Repos, f \in Refs :
          /\ \E x \in Governing(r, f) : x.req = "no-force"
          /\ \E x \in Governing(r, f) : x.req = "no-delete"
          /\ refs[r][f] # NoCommit
          => refs'[r][f] # NoCommit /\ refs[r][f] \in Ancestry(refs'[r][f])]_vars

\* Every read is by a key that may read the repo now, and is recorded.
ReadsAreGovernedAndRecorded ==
    [][act'.kind = "read" =>
          /\ MayAct(act'.by, act'.repo, "guest")
          /\ \E x \in audit' \ audit : x.by = act'.by /\ x.repo = act'.repo /\ x.door = act'.door]_vars

\* A governance document changes only by a command for that document,
\* written against its current version: a command applies at most once and
\* only where it was meant to.
CommandsApplyOnceWhereMeant ==
    [][act'.kind = "govern" => act'.doc = act'.cmd.doc /\ act'.cmd.prev = ver[act'.doc]]_vars

\* ... and only if its signer holds that authority when it applies.  A
\* rebind needs an admin of both channels.
GovernanceByCurrentAuthority ==
    [][act'.kind = "govern" =>
          LET k == act'.cmd.by  d == act'.doc IN
          /\ d[1] \in {"floor", "trusted", "labels"} =>
                /\ commRole[k] = "admin"
                /\ k \in Agents /\ owner[k] # None => commRole[owner[k]] = "admin"
          /\ d[1] \in {"rules", "head", "bind"} => MayAct(k, d[2], "admin")
          /\ d[1] = "bind" => commRole[k] # "none" /\ chanRole[Content[act'.cmd.body]][k] = "admin"]_vars

\* Documents change only by a governance command; nothing else touches them.
GovernedDocsOnlyByCommand ==
    [][gov' # gov => act'.kind = "govern"]_vars

GrantCommandsAuthorized ==
    [][CASE act'.kind = "grant" ->
               LET k == act'.by  g == act'.grant IN
               /\ k = owner[g[1]] /\ ~Owned(k) /\ commRole[k] # "none"
               /\ g[2] \in Repos => Rank[Level(chanRole[ChanOf(g[2])][k])] >= Rank[g[3]]
               /\ g[2] \in Repos => CapsAllow(g[2], g[3])
         [] act'.kind = "revoke" ->
               LET k == act'.by  g == act'.grant IN
               k # owner[g[1]] =>
                   /\ ~Owned(k) /\ commRole[k] # "none"
                   /\ g[2] = "*" => commRole[k] = "admin"
                   /\ g[2] \in Repos => chanRole[ChanOf(g[2])][k] = "admin"
         [] OTHER -> TRUE]_vars

\* An agent's recorded owner never changes.
OwnerPinned == [][\A a \in Agents : owner[a] # None => owner'[a] = owner[a]]_vars

\* The receipt a decision of push p must carry, judged in this state: who
\* acted, for whom, every ref change, the verdict, the rules in force for
\* each ref, the verified signers of what it brings, and the approvals and
\* check results that counted.
IsReceiptOf(x, p, ok) ==
    /\ x.by = p.by /\ x.for = Person(p.by) /\ x.repo = p.repo
    /\ x.cmds = p.cmds /\ x.ok = ok
    /\ x.rules = {<<c.ref, Governing(p.repo, c.ref)>> : c \in p.cmds}
    /\ x.signers = UNION {{<<c.ref, k>> : k \in SignedIn(c)} : c \in p.cmds}
    /\ \A a \in x.evidence : \E c \in p.cmds : a.ref = c.ref
    /\ \A c \in p.cmds :
        LET actual == {a \in x.evidence : a.ref = c.ref}
            eligible == {a \in approvals :
                /\ a.repo = p.repo /\ a.ref = c.ref /\ a.head = c.new
                /\ Reviewer(a.by, p, c)
                /\ (\E y \in Governing(p.repo, c.ref) : y.req = "fresh-target") => a.base = c.old
                /\ \E y \in Governing(p.repo, c.ref) :
                    y.req = "review" \/ (y.req = "codeowners" /\ a.by \in CodeOwners[c.old])}
        IN /\ actual \subseteq eligible
           /\ {a.by : a \in actual} = {a.by : a \in eligible}
           /\ Cardinality(actual) = Cardinality({a.by : a \in actual})
    /\ x.checks =
          UNION {UNION {
              LET current == LatestTrustedRows(rule, p, c) IN
              {q \in current : q.status = "passed"
                /\ \A other \in current : other.by = q.by => other.status # "failed"} :
              rule \in {rule \in Governing(p.repo, c.ref) : rule.req = "check"}} :
              c \in p.cmds}

Unnumbered(x) ==
    [by |-> x.by, for |-> x.for, repo |-> x.repo, cmds |-> x.cmds, ok |-> x.ok,
     rules |-> x.rules, signers |-> x.signers, evidence |-> x.evidence, checks |-> x.checks]

\* Every decision is in the record exactly once, with what it was judged
\* on: a refusal when it is refused, an acceptance when it publishes, with
\* the evidence it was accepted on even if more arrived since.  A push that
\* is accepted and then abandoned leaves no receipt, and no other step
\* writes one.
ReceiptsMatchDecisions ==
    [][LET new == receipts' \ receipts IN
       CASE act'.kind = "accept" /\ ~act'.ok ->
              \E x \in new : new = {x} /\ IsReceiptOf(x, act'.p, FALSE)
         [] act'.kind = "accept" ->
              /\ new = {}
              /\ \E y \in reserved' : y.p = act'.p /\ IsReceiptOf(y.rec, act'.p, TRUE)
         [] act'.kind = "publish" ->
              \E x \in new, y \in reserved :
                  new = {x} /\ y.p = act'.p /\ Unnumbered(x) = y.rec
         [] OTHER -> new = {}]_vars

\* While a push of repo r waits to publish, nothing its judgment rests on
\* changes: no community role, no recorded owner, no role in r's channel,
\* no governance document of the community or of r, and no grant for r
\* changes except by expiry. Other repos stay writable.
ReservationsFenced ==
    [][\A r \in Repos : Fenced(r) =>
          /\ commRole' = commRole /\ owner' = owner
          /\ chanRole'[ChanOf(r)] = chanRole[ChanOf(r)]
          /\ archived'[ChanOf(r)] = archived[ChanOf(r)]
          /\ {q \in posts' : q.repo = r} = {q \in posts : q.repo = r}
          /\ \A d \in DocIds : d[2] \in {None, r} => gov'[d] = gov[d]
          /\ act'.kind # "expire" => {x \in grants : CoversRepo(x, r)} = {x \in grants' : CoversRepo(x, r)}]_vars

\* Every change of who may act in a channel is made by an admin of that
\* channel in its own right, not through a grant, and not while it or its
\* owner is banned.
RoleChangesByCurrentAuthority ==
    [][act'.kind = "role" =>
          LET k == act'.by  ch == act'.ch IN
          /\ commRole[k] # "none" /\ chanRole[ch][k] = "admin"
          /\ k \in Agents /\ owner[k] # None => commRole[owner[k]] # "none"]_vars

EveryGovernanceChangeRecorded ==
    [][act'.kind = "govern" =>
          [cmd |-> act'.cmd, doc |-> act'.doc, ver |-> ver[act'.doc]] \in govlog']_vars

\* Nothing leaves the record.
RecordOnlyGrows ==
    [][receipts \subseteq receipts' /\ audit \subseteq audit' /\ govlog \subseteq govlog']_vars

-----------------------------------------------------------------------------
\* Coverage: each must be violated by the design, which shows the model
\* reaches the behavior.
NeverLandsReviewed ==
    ~\E x \in receipts : x.ok /\ x.evidence # {} /\ \E y \in x.rules : \E z \in y[2] : z.req = "review"
NeverLandsChecked ==
    ~\E x \in receipts : x.ok /\ x.checks # {} /\ \E y \in x.rules : \E z \in y[2] : z.req = "check"
NeverLandsCurrentRerun ==
    ~\E x \in receipts : x.ok /\ \E q \in x.checks : q.name = "ci" /\ q.run = 2
NeverLandsMergeWithProvenance ==
    ~\E x \in receipts : x.ok /\ \E q \in x.checks : q.context = "merge" /\ q.head # q.merge
NeverLandsWithUnreportedProducer ==
    ~\E x \in receipts : x.ok /\ Cardinality(x.checks) = 1
NeverLandsSigned ==
    ~\E x \in receipts : x.ok /\ x.signers # {} /\ x.evidence # {}
                        /\ \E y \in x.rules : \E z \in y[2] : z.req = "signed-commits"
NeverLandsOwned ==
    ~\E x \in receipts : x.ok /\ x.evidence # {} /\ \E y \in x.rules : \E z \in y[2] : z.req = "codeowners"
NeverLandsByAgent == ~\E x \in receipts : x.ok /\ x.by \in Agents
\* An owned agent is accepted on its own channel role, holding no grant for
\* the repo; and one is accepted with no role in the channel at all.
NeverLandsByMemberAgentWithoutGrant ==
    [][\A p \in pending : Accepted(p) /\ p.by \in Agents /\ owner[p.by] # None =>
          \E x \in grants : x[1] = p.by /\ CoversRepo(x, p.repo)]_vars
NeverLandsByGrantOnlyAgent ==
    [][\A p \in pending : Accepted(p) /\ p.by \in Agents =>
          chanRole[ChanOf(p.repo)][p.by] # "none"]_vars
\* A grant never narrows: an agent is accepted on its own role while every
\* grant it holds for the repo is below what the push needs, its owner
\* still in the channel so the grant still credits something.
NeverLandsOverLowerGrant ==
    [][\A p \in pending : Accepted(p) /\ p.by \in Agents /\ owner[p.by] # None
          /\ chanRole[ChanOf(p.repo)][owner[p.by]] # "none"
          /\ (\E x \in grants : x[1] = p.by /\ CoversRepo(x, p.repo)) =>
          \E x \in grants : /\ x[1] = p.by /\ CoversRepo(x, p.repo)
                           /\ \A c \in p.cmds : Rank[x[3]] >= Rank[Baseline(c)]]_vars
\* An owned agent is accepted while a ceiling in force for the repo is below
\* what the push needs: its own role is never capped.
NeverLandsOverCeiling ==
    [][\A p \in pending : Accepted(p) /\ p.by \in Agents /\ owner[p.by] # None =>
          \A c \in p.cmds : CapsAllow(p.repo, Baseline(c))]_vars
\* A member agent keeps its own role when its owner leaves the channel.
NeverLandsWithOwnerOutside ==
    [][\A p \in pending : Accepted(p) /\ p.by \in Agents /\ owner[p.by] # None =>
          chanRole[ChanOf(p.repo)][owner[p.by]] # "none"]_vars
\* An agent with no recorded owner acts on its own role.
NeverLandsByUnownedAgent ==
    [][\A p \in pending : Accepted(p) /\ p.by \in Agents => owner[p.by] # None]_vars
\* A grant reaches the repo of a channel the agent is not in, reads included.
NeverReadsByGrantOnlyAgent ==
    [][act'.kind = "read" /\ act'.by \in Agents =>
          chanRole[ChanOf(act'.repo)][act'.by] # "none"]_vars
\* A repo whose channel is archived is still read.
NeverReadsArchived == [][act'.kind = "read" => ~archived[ChanOf(act'.repo)]]_vars
NeverRebinds == ~\E x \in govlog : x.doc[1] = "bind"
\* An approval's attestation records the agent's owner.
NeverOwnedByApproval == [][act'.kind = "approve" => owner' = owner]_vars
\* A push accepted and then abandoned.
NeverAborts == [][act'.kind # "abort"]_vars

\* A push accepted under a grant publishes after the grant expired, when its
\* agent may no longer even read the repo.
NeverPublishesAfterExpiry ==
    [][act'.kind = "publish" => MayAct(act'.p.by, act'.p.repo, "guest")]_vars

\* An admin changes another repo's rules while a push of r1 waits to publish.
NeverGovernsWhileReserved == [][act'.kind = "govern" => reserved = {}]_vars

\* An approval given before the target moved still counts without a
\* fresh-target rule.
NeverCountsOldBase ==
    ~\E x \in receipts : x.ok /\ \E a \in x.evidence, c \in x.cmds : a.ref = c.ref /\ a.base # c.old

\* A push is refused while an approval of its exact commit names a base
\* other than the tip it moves.
NeverRefusesStaleTarget ==
    [][act'.kind = "accept" /\ ~act'.ok =>
          \A c \in act'.p.cmds, a \in approvals :
             a.repo = act'.p.repo /\ a.ref = c.ref /\ a.head = c.new => a.base = c.old]_vars
=============================================================================

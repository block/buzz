-------------------------- MODULE MCGitGovernance --------------------------
(***************************************************************************)
(* Model-checking instances of GitGovernance.                              *)
(*                                                                         *)
(* One cast and one history serve every instance; Scenario picks which     *)
(* governance the community starts with and which moves each key may make. *)
(* Each scenario is small on purpose: it gives TLC every interleaving of a *)
(* handful of moves that the promises are about, and docs/spec/check.sh    *)
(* runs each one with the design and with the seeded errors it exercises.  *)
(*                                                                         *)
(* The cast:                                                               *)
(*   a   community admin, admin of the repo channel ch1                    *)
(*   b   member of ch1, who pushes; admin of ch1 in "governance"           *)
(*   c   member of ch1, who owns the code at c0 and lands changes          *)
(*   d   member of ch1, who reviews; c1 names d as code owner              *)
(*   m   community member outside ch1                                      *)
(*   g   an agent; b is its owner unless the scenario leaves it unowned    *)
(*       ("authority", where it may register b or m).  It is a guest of    *)
(*       ch1 in "authority", in no channel in "fence" and "roles", where   *)
(*       its grant is its only route, and a member of ch1 otherwise.       *)
(*   ci  the key trusted to report check "ci"                              *)
(*   t2  the key trusted to report check "lint" only                       *)
(*                                                                         *)
(* "fence" has two pushes of r1's main, one by g under a grant that can   *)
(* expire, and an admin who can ban g or change the floor and r2's rules   *)
(* while one of them waits to publish.  "authority" offers grants for r1  *)
(* at two levels and one for r2, so each grant fault has a wrong grant to  *)
(* credit.                                                                 *)
(*                                                                         *)
(* "governance" adds g, owned by a, under a manage grant for r1, trying  *)
(* to rebind r1 to ch2, where a is admin and g is not.  "attest" has g    *)
(* unowned, approving with b's attestation, under a review floor.         *)
(* "unattested" enforces NIP-FI with g unowned and approving with no       *)
(* attestation, beside d's approval, under a review floor.                 *)
(* "alias" has a's c1 on feat and b pointing the new tag v1 at it, under *)
(* a review floor: b brought nothing, so b may approve c1 for main.       *)
(* "cap" has r1 labelled "pay", g in no channel, and b able to grant g   *)
(* push on r1 while a may set a floor capping grants on "pay" repos at    *)
(* read and may make g a member of ch1 in its own right: a grant issued   *)
(* under the cap is refused, one issued before it stops landing, and g's  *)
(* own role is not capped.  a may also make g, or its owner b, a writer   *)
(* of ch1: either way g's grant then credits nothing, and g reads nothing. *)
(* "signed" has every change to main need one approval and signed        *)
(* commits.  d signed c1 and approves it alone; c approves the unsigned x1;  *)
(* g signed c2, and c and g's owner b approve it.  Neither d nor b may      *)
(* fill the slot: signing is their work, whoever pushes it.  b also moves  *)
(* feat to c1 and main to c2 in one push, which c may approve: its receipt  *)
(* names d for feat and d and g for main, so it shows which ref each        *)
(* signer came with.  The commits                                           *)
(* are shown already, as if a branch carried them, so reviewers can see    *)
(* them; a change to main still brings them to main.                       *)
(* "named" has c's approvals name their base, as the relay's do, under a  *)
(* fresh-target floor: one for c1 on c0, and two for c2, on c1 and on c0. *)
(*                                                                         *)
(* The check scenarios vary one part of the contract at a time. Stored    *)
(* legacy rows, reruns, target movement, merge provenance, and two keys   *)
(* under pinned and unpinned policy have separate bounded instances.       *)
(*                                                                         *)
(* The history:   c0 ── c1 ── c2        c0 ── s1 ── s2   (s1 has a secret) *)
(*                  └── x1                                                 *)
(***************************************************************************)
EXTENDS GitGovernance, TLC

CONSTANTS a, b, c, d, m, g, ci, t2, ch1, ch2, r1, r2, main, feat, v1,
          c0, c1, c2, x1, s1, s2, Scenario, MaxVersion, MaxDecisions

MCParent == [x \in Commits |->
               CASE x = c1 -> c0 [] x = c2 -> c1 [] x = x1 -> c0
                 [] x = s1 -> c0 [] x = s2 -> s1 [] OTHER -> NoCommit]

MCCodeOwners == [x \in Commits \cup {NoCommit} |->
                   CASE x = c0 -> {c} [] x = c1 -> {d} [] OTHER -> {}]

\* Who signed what; only "signed" has signed commits.
MCSignedBy == [x \in Commits |->
                 CASE Scenario = "signed" /\ x = c1 -> d
                   [] Scenario = "signed" /\ x = c2 -> g
                   [] OTHER -> None]

Rule(req, f, scope, n, chk) ==
    [req |-> req, ref |-> f, scope |-> scope, n |-> n, check |-> chk,
     context |-> "commit", pin |-> None]

CheckRule(chk, ctx, pin) ==
    [Rule("check", main, "all", 0, chk) EXCEPT !.context = ctx, !.pin = pin]

\* Governance bodies, by name.
MCContent ==
    [x \in {"none", "review", "fresh", "check", "owners", "rules", "secrets",
            "trust", "trust-two", "pay", "repo", "repo2", "main", "feat", "bind1", "bind2", "cap",
            "check-runs", "check-target", "check-merge", "check-pin", "signed"} |->
       CASE x = "none"    -> {}
         [] x = "review"  -> {Rule("review", main, "all", 1, None)}
         [] x = "fresh"   -> {Rule("review", main, "all", 1, None),
                              Rule("fresh-target", main, "all", 0, None)}
         [] x = "check"   -> {CheckRule("ci", "commit", None)}
         [] x = "check-runs" -> {CheckRule("ci", "commit", None), CheckRule("lint", "commit", None)}
         [] x = "check-target" -> {CheckRule("ci", "target", None)}
         [] x = "check-merge" -> {CheckRule("ci", "merge", None)}
         [] x = "check-pin" -> {CheckRule("ci", "commit", ci)}
         [] x = "owners"  -> {Rule("codeowners", main, "all", 0, None)}
         [] x = "signed"  -> {Rule("review", main, "all", 1, None),
                              Rule("signed-commits", main, "all", 0, None)}
         [] x = "rules"   -> {Rule("require-patch", main, "all", 0, None),
                              Rule("no-force", v1, "pay", 0, None),
                              Rule("no-delete", v1, "pay", 0, None)}
         [] x = "secrets" -> {Rule("admin-push", main, "all", 0, None)}
         [] x = "trust"   -> {<<"ci", ci>>, <<"lint", t2>>}
         [] x = "trust-two" -> {<<"ci", ci>>, <<"ci", t2>>, <<"lint", ci>>}
         [] x = "pay"     -> {"pay"}
         [] x = "repo"    -> {Rule("no-force", main, "repo", 0, None)}
         [] x = "repo2"   -> {Rule("no-delete", main, "repo", 0, None)}
         [] x = "main"    -> main
         [] x = "feat"    -> feat
         [] x = "bind1"   -> ch1
         [] x = "bind2"   -> ch2
         [] x = "cap"     -> {Rule("grant-cap", None, "pay", 0, "guest")}]

S == Scenario

CheckEvent(k, name, ctx, f, head, base, merge, run, status) ==
    [by |-> k, name |-> name, repo |-> r1, context |-> ctx, ref |-> f,
     head |-> head, base |-> base, merge |-> merge, signed |-> TRUE, run |-> run, status |-> status]

CommitCheck(k, name, run, status) ==
    CheckEvent(k, name, "commit", main, c1, c0, NoCommit, run, status)

Legacy(status, seq) ==
    PostRow([CommitCheck(ci, "ci", 0, status) EXCEPT !.signed = FALSE], seq)

MCAttested == S = "unattested"

StartFloor ==
    CASE S \in {"review", "fresh", "check", "owners", "rules", "secrets", "signed"} -> S
      [] S = "named" -> "fresh"
      [] S \in {"check-runs", "check-target", "check-merge", "check-pin"} -> S
      [] S \in {"check-legacy", "check-signed-legacy", "check-rotate"} -> "check"
      [] S \in {"staleok", "repush", "alias", "attest", "unattested"} -> "review"
      [] OTHER -> "none"

MCInit ==
    [commRole |-> [k \in Keys |-> IF k = a THEN "admin" ELSE "member"],
     chanRole |-> [ch \in Channels |-> [k \in Keys |->
                     CASE ch = ch1 /\ k = a -> "admin"
                       [] ch = ch1 /\ k = b -> IF S \in {"governance", "roles"} THEN "admin" ELSE "member"
                       [] S = "stored" /\ ch = ch1 /\ k = c -> "admin"
                       [] ch = ch1 /\ k \in {c, d, ci, t2} -> "member"
                       [] ch = ch1 /\ k = g -> CASE S = "authority" -> "guest"
                                                   [] S \in {"roles", "fence", "stored", "cap"} -> "none"
                                                   [] OTHER -> "member"
                       [] ch = ch2 /\ k = a -> "admin"
                       [] OTHER -> "none"]],
     owner    |-> [x \in Agents |-> CASE S \in {"authority", "attest", "unattested"} -> None
                                     [] S = "governance" -> a
                                     [] OTHER -> b],
     grants   |-> CASE S \in {"review", "fence"} -> {<<g, r1, "member">>}
                    [] S \in {"roles", "governance"} -> {<<g, r1, "admin">>}
                    [] OTHER -> {},
     gov      |-> [x \in DocIds |->
                     CASE x[1] = "floor"   -> StartFloor
                       [] x[1] = "trusted" -> IF S \in {"check-runs", "check-pin", "check-rotate"}
                                                THEN "trust-two" ELSE "trust"
                       [] x[1] = "labels"  -> IF S \in {"rules", "cap"} /\ x[2] = r1 THEN "pay" ELSE "none"
                       [] x[1] = "rules"   -> IF S = "rules" /\ x[2] = r1 THEN "repo2" ELSE "none"
                       [] x[1] = "bind"    -> "bind1"
                       [] x[1] = "head"    -> "main"],
     refs     |-> [r \in Repos |-> [f \in Refs |->
                     CASE r = r2 /\ f = main -> c1
                       [] S = "alias" /\ r = r1 /\ f = feat -> c1
                       [] S = "alias" /\ r = r1 /\ f = v1 -> NoCommit
                       [] OTHER -> c0]],
     visible  |-> [r \in Repos |-> CASE S = "signed" /\ r = r1 -> {c0, c1, c2, x1}
                                     [] r = r2 \/ S \in {"repush", "alias", "attest", "unattested"} -> {c0, c1}
                                     [] OTHER -> {c0}],
     pushed   |-> IF S \in {"repush", "alias"} THEN {<<a, r1, c1>>} ELSE {},
     posts    |-> CASE S = "check-legacy" -> {Legacy("passed", 0), Legacy("failed", 1)}
                     [] S = "check-signed-legacy" -> {Legacy("failed", 0), Legacy("passed", 1)}
                     [] OTHER -> {}]

Push(k, cmds) == <<k, r1, cmds>>
One(f, x) == {<<f, x>>}

MCProposals ==
    CASE S = "authority" -> {Push(b, One(main, c1)), Push(g, One(main, c1)), Push(m, One(main, c1))}
      [] S = "stored" -> {<<g, r2, One(feat, c1)>>, <<g, r2, One(main, c2)>>}
      [] S = "review"    -> {Push(a, One(feat, c1)), Push(g, One(feat, c2)),
                             Push(c, One(main, c1)), Push(c, One(main, c2))}
      [] S = "named"     -> {Push(b, One(main, c1)), Push(b, One(main, c2))}
      [] S = "signed"    -> {Push(b, One(main, c1)), Push(b, One(main, x1)), Push(a, One(main, c2)),
                             Push(b, {<<feat, c1>>, <<main, c2>>})}
      [] S \in {"fresh", "staleok"} ->
                            {Push(b, One(feat, c2)), Push(b, One(main, c1)), Push(b, One(main, c2))}
      [] S \in {"check", "owners"} -> {Push(b, One(feat, c1)), Push(b, One(main, c1))}
      [] S \in {"check-runs", "check-legacy", "check-signed-legacy", "check-pin", "check-rotate"} -> {Push(b, One(main, c1))}
      [] S = "check-target" -> {Push(b, One(main, c1)), Push(b, One(main, c2))}
      [] S = "check-merge" -> {Push(b, One(main, c1)), Push(b, One(main, c2))}
      [] S = "rules"     -> {Push(b, One(main, c1)), Push(a, One(v1, NoCommit))}
      [] S = "secrets"   -> {Push(b, One(main, s2)), Push(b, One(feat, s1)), Push(b, One(feat, s2)),
                             Push(b, {<<feat, c1>>, <<main, c1>>})}
      [] S = "reads"     -> {Push(b, One(feat, c1))}
      [] S = "repush"    -> {Push(b, One(feat, c1)), Push(c, One(main, c1))}
      [] S = "alias"     -> {Push(b, One(v1, c1)), Push(c, One(main, c1))}
      [] S \in {"attest", "unattested"} -> {Push(c, One(main, c1))}
      [] S = "fence"     -> {Push(b, One(main, c1)), Push(g, One(main, x1))}
      [] S = "cap"       -> {Push(g, One(main, c1))}
      [] OTHER -> {}

\* An agent's approval carries its owner's attestation (see HumanSlot).
Approves(keys, f, x) == {<<k, r1, f, x, IF k \in Agents THEN b ELSE None>> : k \in keys}
MCReviews ==
    CASE S = "review" -> Approves({b, c, d, g, ci}, main, c1) \cup Approves({d}, feat, c2)
                         \cup Approves({b}, main, c2) \cup {<<d, r2, main, c1, None>>}
      [] S \in {"fresh", "staleok"} -> Approves({c}, main, c1) \cup Approves({c}, main, c2)
      [] S = "owners" -> Approves({c, d}, main, c1)
      [] S = "signed" -> Approves({d}, main, c1) \cup Approves({c}, main, x1) \cup Approves({b, c}, main, c2)
      [] S = "repush" -> Approves({b}, main, c1)
      [] S = "alias"  -> Approves({a, b}, main, c1)
      [] S = "attest" -> Approves({g}, main, c1)
      [] S = "unattested" -> {<<g, r1, main, c1, None>>, <<d, r1, main, c1, None>>}
      [] S = "named"  -> {<<c, r1, main, c1, None, c0>>, <<c, r1, main, c2, None, c1>>,
                          <<c, r1, main, c2, None, c0>>}
      [] OTHER -> {}

MCPosts ==
    CASE S = "check" ->
        {CommitCheck(ci, "ci", 1, "passed"), CommitCheck(ci, "ci", 2, "failed"),
         CommitCheck(m, "ci", 1, "passed"), CommitCheck(t2, "ci", 1, "passed")}
      [] S = "check-runs" ->
        {CommitCheck(ci, "ci", 1, "passed"), CommitCheck(ci, "ci", 2, "pending"),
         CommitCheck(ci, "ci", 2, "passed"), CommitCheck(ci, "ci", 2, "failed"),
         CommitCheck(ci, "lint", 1, "passed")}
      [] S = "check-target" ->
        {CheckEvent(ci, "ci", "target", main, c1, c0, NoCommit, 1, "passed"),
         CheckEvent(ci, "ci", "target", feat, c1, c0, NoCommit, 1, "passed"),
         CommitCheck(ci, "ci", 1, "passed"),
         CheckEvent(ci, "ci", "target", main, c2, c0, NoCommit, 1, "passed"),
         CheckEvent(ci, "ci", "target", main, c2, c1, NoCommit, 1, "passed")}
      [] S = "check-merge" ->
        {CheckEvent(ci, "ci", "merge", main, x1, c0, c1, 1, "passed"),
         CheckEvent(ci, "ci", "merge", feat, x1, c0, c1, 1, "passed"),
         CheckEvent(ci, "ci", "merge", main, c2, c0, c1, 1, "failed"),
         CheckEvent(ci, "ci", "merge", main, c2, c0, c1, 2, "pending"),
         CheckEvent(ci, "ci", "merge", main, x1, c0, c2, 1, "passed")}
      [] S = "check-signed-legacy" -> {CommitCheck(ci, "ci", 1, "failed")}
      [] S \in {"check-pin", "check-rotate"} ->
        {CommitCheck(ci, "ci", 1, "passed"), CommitCheck(t2, "ci", 1, "passed"),
         CommitCheck(t2, "ci", 2, "failed")}
      [] OTHER -> {}

MCRoleChanges ==
    CASE S = "authority" -> {<<ch1, b, "none">>, <<ch1, g, "member">>, <<ch1, g, "admin">>}
      [] S = "review"    -> {<<ch1, d, "none">>}
      [] S = "reads"     -> {<<ch1, b, "none">>}
      [] S = "governance" -> {<<ch1, b, "member">>}
      [] S = "roles"     -> {<<ch1, d, "admin">>}
      [] S = "cap"       -> {<<ch1, g, "member">>, <<ch1, g, "writer">>, <<ch1, b, "writer">>}
      [] OTHER -> {}

MCBans == CASE S = "authority" -> {<<a, b>>} [] S = "fence" -> {<<a, g>>} [] OTHER -> {}

MCRegistrations == IF S = "authority" THEN {<<g, b>>, <<g, m>>} ELSE {}
MCGrantChoices ==
    CASE S = "authority" -> {<<g, r1, "member">>, <<g, r1, "guest">>, <<g, r2, "member">>}
      [] S = "stored" -> {<<g, "*", "member">>}
      [] S = "cap"    -> {<<g, r1, "member">>}
      [] OTHER -> {}

MCReadChoices ==
    CASE S = "reads"   -> {<<k, r1, x>> : k \in {b, m}, x \in Doors}
      [] S = "authority" -> {<<g, r1, "fetch">>}
      [] S = "secrets" -> {<<c, r1, "evidence">>}
      [] S \in {"fence", "cap"} -> {<<g, r1, "fetch">>}
      [] OTHER -> {}

MCGovChoices ==
    CASE S = "fence" -> {<<a, <<"floor", None>>, "review">>, <<a, <<"rules", r2>>, "repo">>}
      [] S = "cap"   -> {<<a, <<"floor", None>>, "cap">>}
      [] S = "governance" ->
         {<<a, <<"floor", None>>, "review">>, <<b, <<"floor", None>>, "review">>,
          <<b, <<"labels", r1>>, "pay">>, <<b, <<"rules", r1>>, "repo">>,
          <<b, <<"rules", r2>>, "repo">>, <<a, <<"rules", r2>>, "repo2">>,
          <<m, <<"head", r1>>, "feat">>, <<m, <<"bind", r1>>, "bind2">>,
          <<b, <<"bind", r1>>, "bind2">>, <<a, <<"bind", r1>>, "bind2">>,
          <<g, <<"bind", r1>>, "bind2">>}
      [] OTHER -> {}

MCTagChoices == IF S = "governance" THEN {<<b, r1, "pay">>} ELSE {}
MCArchives == IF S = "reads" THEN {r1} ELSE {}

\* RepoKey: the agent announced r1, so both shortcut errors are reachable;
\* in "governance" an outsider announced it.
MCRepoKey == [r \in Repos |-> IF S = "governance" THEN m ELSE g]

\* Outside NIP-FI the relay knows an agent only by its attestation (see
\* HumanSlot), so every agent's approval carries one; under it, none need.
ASSUME \A e \in MCReviews : e[1] \in Agents /\ ~MCAttested => e[5] # None

\* Only wildcard authority can land here. After its land, revocation
\* removes that route from another pending push which otherwise could land.
NeverStopsAfterWildcardLand ==
    [][~(act.kind = "revoke" /\ act.grant = <<g, "*", "member">>
         /\ (\E rec \in receipts : rec.ok /\ rec.repo = r2 /\ rec.by = g)
         /\ act'.kind = "accept" /\ ~act'.ok /\ act'.p.by = g /\ act'.p.repo = r2
         /\ \A cmd \in act'.p.cmds : cmd.old = refs[r2][cmd.ref])]_vars

\* In "alias", b only points v1 at c1, which feat already carries: b
\* brought nothing, so b's approval may count for c1 on main after that.
NeverAliasCreatorReviews ==
    ~\E x, y \in receipts : /\ y.ok /\ y.by = b /\ x.ok /\ x.seq > y.seq
                           /\ \E e \in x.evidence : e.by = b

Bounded ==
    /\ Cardinality(receipts) <= MaxDecisions /\ Cardinality(audit) <= MaxDecisions
    /\ Cardinality(govlog) <= MaxVersion

\* Reachability: after a target advance, the result for the new base lands.
NeverLandsAdvancedTarget ==
    ~\E x \in receipts :
        x.ok /\ \E q \in x.checks : q.context = "target" /\ q.base = c1

\* Reachability: one run's results for two bases of the same head are both
\* admitted, because a target's base is part of its run key.
NeverAdmitsBothTargetBases ==
    ~\E q, o \in posts : q.context = "target" /\ o.context = "target"
                       /\ q.head = o.head /\ q.run = o.run /\ q.base # o.base

=============================================================================

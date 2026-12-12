---------------------- MODULE MCGitDiscussionAudience ----------------------
(***************************************************************************)
(* Model-checking instances of GitDiscussionAudience.                      *)
(*                                                                         *)
(* Scenarios keep each check exhaustive and fast (seconds in TLC) while    *)
(* isolating each acceptance lap and each seeded fault so docs/spec/check.sh*)
(* can verify both that a seeded fault breaks its named property and that  *)
(* it does not break orthogonal properties.                                *)
(*                                                                         *)
(* Scenarios:                                                              *)
(*   "full"       all five laps combined (orphan reply, legacy write,      *)
(*                open -> private flip, live eviction + re-admission,      *)
(*                credential-scoped member, Git-only grantee, ambiguous    *)
(*                event, ordinary note, missing channel binding)           *)
(*   "go-private" repo starts open with a non-grantee outsider; events are *)
(*                stamped before channel flips private                     *)
(*   "evict"      member subscribes live to private repo channel, then is  *)
(*                evicted (with re-admission also reachable)               *)
(*   "grant"      Git-only grantee beside channel member on private repo   *)
(*   "orphan"     reply with forged `a` tag (r2) arriving before root (r1) *)
(*   "nonlive"    req/search/count reads by member and non-grantee outsider*)
(*   "scoped"     channel member whose credential excludes the repo channel*)
(*   "missing"    private repo whose bound channel is missing / deleted    *)
(***************************************************************************)
EXTENDS GitDiscussionAudience

CONSTANTS
    owner, mem, out, grantU, scoped,
    ch1, ch2, r1, r2,
    eRoot, eReply, eAmbig, eOrd, eUnbound,
    Scenario

S == Scenario

MCReaders ==
    CASE S = "go-private" -> {owner, out}
      [] S = "evict"      -> {owner, mem}
      [] S = "grant"      -> {owner, grantU}
      [] S = "orphan"     -> {owner, out}
      [] S = "nonlive"    -> {owner, out}
      [] S = "scoped"     -> {owner, scoped}
      [] S = "missing"    -> {owner, out}
      [] OTHER            -> {mem, out, grantU, scoped}

MCEvents ==
    CASE S = "go-private" -> {eRoot, eReply, eAmbig, eOrd}
      [] S = "evict"      -> {eRoot, eReply, eAmbig, eOrd}
      [] S = "grant"      -> {eRoot, eReply, eAmbig, eOrd}
      [] S = "orphan"     -> {eRoot, eReply, eAmbig}
      [] S = "nonlive"    -> {eRoot, eReply, eAmbig, eOrd}
      [] S = "scoped"     -> {eRoot, eReply}
      [] S = "missing"    -> {eRoot, eUnbound}
      [] OTHER            -> {eRoot, eReply, eAmbig, eOrd}

MCEventKind ==
    [e \in MCEvents |->
        CASE e = eRoot    -> "nip34"
          [] e = eUnbound -> "nip34"
          [] e = eReply   -> "reply"
          [] e = eAmbig   -> "ambiguous"
          [] e = eOrd     -> "ordinary"]

MCParent ==
    [e \in MCEvents |->
        IF e = eReply THEN eRoot ELSE None]

MCOwnRepo ==
    [e \in MCEvents |->
        CASE e = eRoot    -> r1
          [] e = eUnbound -> r2
          [] OTHER        -> None]

\* Forged `a` tag on eReply points to unbound public repo r2 while its real
\* root eRoot belongs to private repo r1.
MCClaimedRepo ==
    [e \in MCEvents |->
        CASE e = eReply   -> r2
          [] e = eRoot    -> r1
          [] e = eUnbound -> r2
          [] OTHER        -> None]

\* `scoped` is a member of ch1, but its credential only permits ch2.
MCCredScope ==
    [u \in MCReaders |->
        IF u = scoped THEN {ch2} ELSE {ch1, ch2}]

MCGitGrant ==
    IF grantU \in MCReaders THEN {<<grantU, r1>>} ELSE {}

\* r1 is bound to ch1; r2 is unbound (None), exercising the deliberate
\* community-public positive control alongside ch1 / Missing bindings.
MCInitBind ==
    [r \in {r1, r2} |-> IF r = r1 THEN ch1 ELSE None]

\* In "full" and "go-private", ch1 starts open so GoPrivate(ch1) is exercised
\* alongside private-channel enforcement.
MCInitPrivate ==
    [ch \in {ch1, ch2} |->
        CASE ch = ch1 -> S \notin {"full", "go-private"}
          [] ch = ch2 -> FALSE]

MCInitMember ==
    [ch \in {ch1, ch2} |->
        CASE ch = ch1 -> ({owner, mem, scoped} \cap MCReaders)
          [] ch = ch2 -> {}]

\* Start with liveSubs empty in "evict" so SubscribeLive races with Evict/Admit.
\* In scenarios where subscribe-time snapshots are unused, pre-subscribing
\* explores the exact same audience states and deliveries without a 2^|R| factor.
MCInitLiveSubs ==
    IF S = "evict" THEN {} ELSE MCReaders

MCAllowLegacy    == S \in {"full", "nonlive"}
MCAllowGoPrivate == S \in {"full", "go-private"}
MCAllowEvict     == S \in {"full", "evict"}
MCAllowAdmit     == S \in {"full", "evict"}
MCAllowBindMiss  == S \in {"full", "missing"}

MCAllowPaths ==
    CASE S = "evict"      -> {"live", "req"}
      [] S = "nonlive"    -> {"req", "search", "count"}
      [] S = "go-private" -> {"live", "req", "search", "count"}
      [] S = "grant"      -> {"live", "req", "search", "count"}
      [] S = "orphan"     -> {"live", "req"}
      [] S = "scoped"     -> {"live", "req"}
      [] S = "missing"    -> {"live", "req"}
      [] OTHER            -> {"live", "req", "search", "count"}

\* `act` is a write-only observation record (never read unprimed by Next or
\* any invariant), so omitting it from TLC's visited-state view preserves
\* every reachable state and every transition checked by action properties.
MCView == <<stored, coord, bind, isPrivate, member, evicted, liveSubs,
            liveSnapshot, stampAudience>>

=============================================================================
